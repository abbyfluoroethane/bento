//! `NetworkSync`, runner reboots, and the routes of the controller machine (SPEC 9.4, 9.8).

use std::collections::VecDeque;
use std::sync::Mutex as StdMutex;

use bento_store::HostSeen;
use time::OffsetDateTime;

use super::*;

const KONATA: &str = "ebb80f403ef641deaa486417f2b6992a";
const TSUKASA: &str = "167eeb6836c44115aa084e7780e4328c";

fn down() -> ClientError {
    ClientError::UnexpectedStatus {
        status: reqwest::StatusCode::BAD_GATEWAY,
        body: "connection refused".into(),
    }
}

fn applied() -> Result<Reply, ClientError> {
    Ok(Reply::NetworkApplied {
        bridges: 0,
        routes_added: 0,
        routes_removed: 0,
        routes_unchanged: 0,
    })
}

struct CountingClient {
    applies: StdMutex<usize>,
    replies: StdMutex<VecDeque<Result<Reply, ClientError>>>,
}

#[async_trait]
impl Client for CountingClient {
    async fn call(&self, _endpoint: &str, envelope: Envelope) -> Result<Reply, ClientError> {
        if matches!(envelope.op, Operation::ApplyNetwork { .. }) {
            *self.applies.lock().unwrap() += 1;
        }
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(applied)
    }
}

async fn setup() -> (tempfile::TempDir, NetworkSync, Arc<CountingClient>, Host) {
    let (directory, sync, client, runner, _) = setup_with_store().await;
    (directory, sync, client, runner)
}

async fn setup_with_store() -> (
    tempfile::TempDir,
    NetworkSync,
    Arc<CountingClient>,
    Host,
    Store,
) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path().join("bento.db"))
        .await
        .unwrap();
    let controller = store
        .ensure_host(KONATA, "konata", "qemu:///system")
        .await
        .unwrap();
    let runner = store
        .register_runner("tsukasa", "http://10.0.0.97:10443", "10.0.0.97")
        .await
        .unwrap();
    store
        .observe_host(
            runner.id,
            HostSeen {
                machine_id: Some(TSUKASA.into()),
                ..HostSeen::default()
            },
        )
        .await
        .unwrap();
    let runner = store.host(runner.id).await.unwrap();
    let (_, lease) = watch::channel(Lease {
        holder_id: "controller-a".into(),
        epoch: 1,
        expires_at: OffsetDateTime::now_utc() + Duration::from_secs(60),
    });
    let client = Arc::new(CountingClient {
        applies: StdMutex::new(0),
        replies: StdMutex::new(VecDeque::new()),
    });
    let sync = NetworkSync::new(
        store.clone(),
        lease,
        bento_network::Plan::new("10.100.0.0/16").unwrap(),
        bento_network::PortRange {
            from: 3000,
            to: 9999,
        },
        controller.id,
    )
    .with_client(client.clone());
    (directory, sync, client, runner, store)
}

#[tokio::test]
async fn unchanged_state_and_an_unchanged_boot_are_not_resent() {
    let (_directory, sync, client, runner) = setup().await;
    sync.note_boot(runner.id, Some("boot-1")).await;
    sync.sync_host(&runner).await.unwrap();
    sync.note_boot(runner.id, Some("boot-1")).await;
    sync.sync_host(&runner).await.unwrap();
    assert_eq!(*client.applies.lock().unwrap(), 1);
}

#[tokio::test]
async fn a_rebooted_runner_gets_its_network_again() {
    // A reboot erases routes, proxy ARP, and masquerade while the
    // database stays the same (SPEC 9.8).
    let (_directory, sync, client, runner) = setup().await;
    sync.note_boot(runner.id, Some("boot-1")).await;
    sync.sync_host(&runner).await.unwrap();

    assert!(
        sync.note_boot(runner.id, Some("boot-2")).await,
        "a new boot ID"
    );
    sync.sync_host(&runner).await.unwrap();
    assert_eq!(*client.applies.lock().unwrap(), 2, "resent after a reboot");

    // And it settles again once the new boot is applied.
    sync.note_boot(runner.id, Some("boot-2")).await;
    sync.sync_host(&runner).await.unwrap();
    assert_eq!(*client.applies.lock().unwrap(), 2);
}

#[tokio::test]
async fn a_runner_that_reports_no_boot_id_is_not_resent_to() {
    let (_directory, sync, client, runner) = setup().await;
    sync.note_boot(runner.id, None).await;
    sync.sync_host(&runner).await.unwrap();
    sync.note_boot(runner.id, None).await;
    sync.sync_host(&runner).await.unwrap();
    assert_eq!(*client.applies.lock().unwrap(), 1);
}

#[tokio::test]
async fn note_boot_says_whether_the_boot_id_changed() {
    let (_directory, sync, _client, runner) = setup().await;
    assert!(
        !sync.note_boot(runner.id, Some("boot-1")).await,
        "first sight"
    );
    assert!(!sync.note_boot(runner.id, Some("boot-1")).await, "same ID");
    assert!(
        !sync.note_boot(runner.id, None).await,
        "an empty ID infers nothing"
    );
    assert!(
        !sync.note_boot(runner.id, Some("boot-1")).await,
        "empty did not reset"
    );
    assert!(
        sync.note_boot(runner.id, Some("boot-2")).await,
        "different ID"
    );
}

// ---- recording the result of an apply (SPEC 15.7) ----

async fn network_error(store: &Store, host_id: HostId) -> Option<Option<String>> {
    store
        .host_network(host_id)
        .await
        .unwrap()
        .map(|result| result.error)
}

#[tokio::test]
async fn a_failed_apply_records_the_error_and_a_later_success_clears_it() {
    let (_directory, sync, client, runner, store) = setup_with_store().await;
    assert_eq!(network_error(&store, runner.id).await, None, "nothing yet");
    client.replies.lock().unwrap().push_back(Err(down()));

    assert!(!sync.converge(&runner).await);
    let error = network_error(&store, runner.id).await.unwrap().unwrap();
    assert!(error.contains("connection refused"), "{error}");

    // The failed digest is not cached, so the next tick sends again.
    assert!(sync.converge(&runner).await);
    assert_eq!(*client.applies.lock().unwrap(), 2);
    assert_eq!(network_error(&store, runner.id).await, Some(None));
}

#[tokio::test]
async fn a_skipped_send_leaves_a_recorded_error_in_place() {
    let (_directory, sync, client, runner, store) = setup_with_store().await;
    assert!(sync.converge(&runner).await);
    // Something else recorded an error. A skip must not clear it, and
    // must not write at all.
    store
        .record_network_result(runner.id, Some("route table full".into()))
        .await
        .unwrap();
    let before = store.host_network(runner.id).await.unwrap().unwrap();

    assert!(sync.converge(&runner).await, "the skip is converged");

    assert_eq!(*client.applies.lock().unwrap(), 1, "nothing was sent");
    let after = store.host_network(runner.id).await.unwrap().unwrap();
    assert_eq!(after.error.as_deref(), Some("route table full"));
    assert_eq!(after.checked_at, before.checked_at, "no write");
}

#[tokio::test]
async fn a_failed_send_does_not_leave_the_old_digest_trusted() {
    let (_directory, sync, client, runner, store) = setup_with_store().await;
    assert!(sync.converge(&runner).await);
    // An acknowledgement stays current, so a send that fails must clear it.
    sync.hosts
        .lock()
        .await
        .entry(runner.id)
        .or_default()
        .failed();
    client.replies.lock().unwrap().push_back(Err(down()));
    assert!(!sync.converge(&runner).await);
    assert!(sync.converge(&runner).await);
    assert_eq!(*client.applies.lock().unwrap(), 3);
    assert_eq!(network_error(&store, runner.id).await, Some(None));
}

// ---- restore after a runner restart (SPEC 14.5) ----

use bento_runner::{Capabilities, Health};
use tokio::sync::Notify;

/// One scripted runner: health, capabilities, inventory, and network.
struct ScriptedRunner {
    boot_id: StdMutex<String>,
    apply_fails: StdMutex<bool>,
}

#[async_trait]
impl Client for ScriptedRunner {
    async fn call(&self, _endpoint: &str, envelope: Envelope) -> Result<Reply, ClientError> {
        match envelope.op {
            Operation::Health => Ok(Reply::Health(Health {
                protocol_version: PROTOCOL_VERSION,
                machine_id: TSUKASA.into(),
                hostname: "tsukasa.example.org".into(),
                accepted_epoch: 1,
                boot_id: Some(self.boot_id.lock().unwrap().clone()).filter(|id| !id.is_empty()),
            })),
            Operation::Capabilities => Ok(Reply::Capabilities(Capabilities {
                arch: bento_types::Arch::Aarch64,
                cpu_count: 8,
                memory_total_mib: 7549,
                storage_total_gib: 164,
                storage_available_gib: 153,
                hypervisor_version: "libvirt local RPC".into(),
            })),
            Operation::ApplyNetwork { .. } if *self.apply_fails.lock().unwrap() => Err(down()),
            Operation::ApplyNetwork { .. } => applied(),
            Operation::Inventory => Ok(Reply::Inventory(bento_runner::Inventory {
                domains: vec![],
            })),
            other => panic!("unscripted {other:?}"),
        }
    }
}

#[derive(Default)]
struct RecordingRestore {
    calls: StdMutex<Vec<bento_types::HostId>>,
    results: StdMutex<VecDeque<anyhow::Result<()>>>,
    /// When set, a restore waits here until the test releases it.
    gate: StdMutex<Option<Arc<Notify>>>,
}

#[async_trait]
impl HostRestore for RecordingRestore {
    async fn restore_host(&self, host_id: HostId) -> anyhow::Result<()> {
        self.calls.lock().unwrap().push(host_id);
        let gate = self.gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        self.results.lock().unwrap().pop_front().unwrap_or(Ok(()))
    }
}

struct Poll {
    _directory: tempfile::TempDir,
    task: PollTask,
    sweep: Sweep,
    runner: Arc<ScriptedRunner>,
    restore: Arc<RecordingRestore>,
    host: Host,
}

async fn poll() -> Poll {
    let (directory, sync, _client, host, store) = setup_with_store().await;
    let runner = Arc::new(ScriptedRunner {
        boot_id: StdMutex::new("boot-1".into()),
        apply_fails: StdMutex::new(false),
    });
    let restore = Arc::new(RecordingRestore::default());
    let (_, lease) = watch::channel(Lease {
        holder_id: "controller-a".into(),
        epoch: 1,
        expires_at: OffsetDateTime::now_utc() + Duration::from_secs(60),
    });
    let mut task = PollTask::with_client(store, lease, runner.clone());
    task.network = Some(sync.with_client(runner.clone()));
    task.restore = Some(restore.clone());
    Poll {
        _directory: directory,
        task,
        sweep: Sweep::default(),
        runner,
        restore,
        host,
    }
}

impl Poll {
    /// One tick, then every restore task it started runs to its end.
    async fn tick(&mut self) {
        self.start_tick().await;
        while let Some(result) = self.sweep.restore_tasks.join_next_with_id().await {
            self.task.finish_restore(result, &mut self.sweep);
        }
    }

    /// One tick; a restore task that waits at its gate keeps running.
    async fn start_tick(&mut self) {
        let image_sync = ImageSync::with_client(
            self.task.store.clone(),
            LeaseSource::Held(self.task.lease.clone()),
            Arc::clone(&self.task.client),
        );
        let hosts = self.task.tick().await.unwrap();
        self.task.sweep(hosts, &image_sync, &mut self.sweep).await;
    }

    fn restores(&self) -> usize {
        self.restore.calls.lock().unwrap().len()
    }
}

#[tokio::test]
async fn a_new_boot_id_restores_once_and_the_same_id_does_not() {
    let mut poll = poll().await;
    poll.tick().await;
    assert_eq!(poll.restores(), 1, "the first healthy tick");

    poll.tick().await;
    poll.tick().await;
    assert_eq!(poll.restores(), 1, "the same boot ID later");

    *poll.runner.boot_id.lock().unwrap() = "boot-2".into();
    poll.tick().await;
    assert_eq!(*poll.restore.calls.lock().unwrap(), vec![poll.host.id; 2]);

    poll.tick().await;
    assert_eq!(poll.restores(), 2, "boot-2 is known now");
}

#[tokio::test]
async fn an_empty_boot_id_triggers_only_the_first_restore() {
    let mut poll = poll().await;
    *poll.runner.boot_id.lock().unwrap() = String::new();
    poll.tick().await;
    poll.tick().await;
    assert_eq!(poll.restores(), 1);
}

#[tokio::test]
async fn a_failed_network_apply_delays_the_restore_until_one_works() {
    let mut poll = poll().await;
    *poll.runner.apply_fails.lock().unwrap() = true;
    poll.tick().await;
    poll.tick().await;
    assert_eq!(poll.restores(), 0, "no start on a runner with no network");
    let recorded = poll.task.store.host_network(poll.host.id).await.unwrap();
    assert!(recorded.unwrap().error.is_some());

    *poll.runner.apply_fails.lock().unwrap() = false;
    poll.tick().await;
    assert_eq!(poll.restores(), 1);
    let recorded = poll.task.store.host_network(poll.host.id).await.unwrap();
    assert_eq!(recorded.unwrap().error, None, "the success cleared it");
}

#[tokio::test]
async fn a_restore_that_fails_is_tried_again() {
    let mut poll = poll().await;
    poll.restore
        .results
        .lock()
        .unwrap()
        .push_back(Err(anyhow::anyhow!("libvirt busy")));
    poll.tick().await;
    assert_eq!(poll.restores(), 1);
    poll.tick().await;
    assert_eq!(poll.restores(), 2, "kept pending after the error");
    poll.tick().await;
    assert_eq!(poll.restores(), 2, "cleared after the success");
}

#[tokio::test]
async fn ticks_during_a_running_restore_start_no_second_task() {
    let mut poll = poll().await;
    let gate = Arc::new(Notify::new());
    *poll.restore.gate.lock().unwrap() = Some(gate.clone());
    poll.start_tick().await;
    tokio::task::yield_now().await;
    assert_eq!(poll.restores(), 1);
    assert!(poll.task.restores().is_running(poll.host.id));

    // A new boot during the run makes a restore pending, but the host
    // has a task, so none starts.
    *poll.runner.boot_id.lock().unwrap() = "boot-2".into();
    poll.start_tick().await;
    poll.start_tick().await;
    tokio::task::yield_now().await;
    assert_eq!(poll.restores(), 1, "one task for one host");

    gate.notify_one();
    let result = poll.sweep.restore_tasks.join_next_with_id().await.unwrap();
    poll.task.finish_restore(result, &mut poll.sweep);
    assert!(!poll.task.restores().is_running(poll.host.id));

    // The boot change seen during the run is restored afterwards.
    *poll.restore.gate.lock().unwrap() = None;
    poll.tick().await;
    assert_eq!(poll.restores(), 2);
}

#[tokio::test]
async fn a_panicking_restore_frees_the_host() {
    struct Panics;
    #[async_trait]
    impl HostRestore for Panics {
        async fn restore_host(&self, _host_id: HostId) -> anyhow::Result<()> {
            panic!("restore panicked");
        }
    }
    let mut poll = poll().await;
    poll.task.restore = Some(Arc::new(Panics));
    poll.tick().await;
    assert!(!poll.task.restores().is_running(poll.host.id));
    assert!(poll.sweep.restore_running.is_empty());
    // The failure leaves a restore pending for the next tick.
    poll.task.restore = Some(poll.restore.clone());
    poll.tick().await;
    assert_eq!(poll.restores(), 1);
}

// ---- the controller machine (SPEC 3.4) ----

mod local_routes {
    use bento_network::{InterfaceFlag, Route, RouteApplier};

    use super::*;

    #[derive(Default)]
    struct FakeRoutes {
        installed: StdMutex<Vec<Route>>,
        flags: StdMutex<Vec<(String, InterfaceFlag)>>,
        fail_add: bool,
    }

    #[async_trait]
    impl RouteApplier for FakeRoutes {
        async fn installed(&self) -> bento_network::Result<Vec<Route>> {
            Ok(self.installed.lock().unwrap().clone())
        }
        async fn add(&self, route: &Route) -> bento_network::Result<()> {
            if self.fail_add {
                return Err(bento_network::Error::NotSlotPrefix(route.destination));
            }
            self.installed.lock().unwrap().push(*route);
            Ok(())
        }
        async fn remove(&self, route: &Route) -> bento_network::Result<()> {
            self.installed.lock().unwrap().retain(|item| item != route);
            Ok(())
        }
        async fn enable_interface_flag(
            &self,
            interface: &str,
            flag: InterfaceFlag,
        ) -> bento_network::Result<()> {
            self.flags
                .lock()
                .unwrap()
                .push((interface.to_owned(), flag));
            Ok(())
        }
    }

    /// The controller machine with two users, and slot 1 owned by a runner.
    async fn controller(
        routes: Arc<FakeRoutes>,
        own_remote_slot: bool,
    ) -> (tempfile::TempDir, NetworkSync, Store, HostId) {
        let (directory, sync, _client, runner, store) = setup_with_store().await;
        let local = store.hosts().await.unwrap()[0].id;
        store.set_runner_prefix(25).await.unwrap();
        if own_remote_slot {
            store
                .claim_slot(bento_types::SlotNumber(1), runner.id)
                .await
                .unwrap();
        }
        for name in ["riley", "abby"] {
            store
                .register_user(
                    name,
                    format!("{name}@example.org"),
                    None,
                    bento_network::Plan::new("10.100.0.0/16").unwrap().range(),
                )
                .await
                .unwrap();
        }
        (directory, sync.with_routes(routes), store, local)
    }

    #[tokio::test]
    async fn the_controller_machine_routes_to_a_remote_slot_with_no_runner_entry() {
        let routes = Arc::new(FakeRoutes::default());
        let (_dir, sync, store, local) = controller(routes.clone(), true).await;

        sync.converge_local().await;

        let installed = routes.installed.lock().unwrap().clone();
        assert_eq!(installed.len(), 2, "one route for each user");
        assert!(
            installed
                .iter()
                .all(|route| route.next_hop.to_string() == "10.0.0.97")
        );
        let flags = routes.flags.lock().unwrap().clone();
        assert!(flags.contains(&("bento0".to_owned(), InterfaceFlag::ProxyArp)));
        assert!(flags.contains(&("bento1".to_owned(), InterfaceFlag::Forwarding)));
        assert_eq!(network_error(&store, local).await, Some(None));
    }

    #[tokio::test]
    async fn a_machine_with_no_remote_slot_runs_no_command() {
        let routes = Arc::new(FakeRoutes::default());
        let (_dir, sync, store, local) = controller(routes.clone(), false).await;

        sync.converge_local().await;

        assert!(routes.installed.lock().unwrap().is_empty());
        assert!(routes.flags.lock().unwrap().is_empty());
        assert_eq!(network_error(&store, local).await, None, "nothing recorded");
    }

    #[tokio::test]
    async fn a_failed_route_is_recorded_for_placement() {
        let routes = Arc::new(FakeRoutes {
            fail_add: true,
            ..FakeRoutes::default()
        });
        let (_dir, sync, store, local) = controller(routes, true).await;

        sync.converge_local().await;

        let error = network_error(&store, local).await.unwrap();
        assert!(error.is_some(), "the failure is on the machine's row");
    }
}
