use super::*;

#[tokio::test]
async fn restore_batches() {
    let mut f = fixture(false, false);
    f.manager.batch_size = 2;
    seed_restore(&f, 5).await;
    f.manager.restore().await.unwrap();
    let calls = f.fake.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("start "))
            .count(),
        5
    );
}

#[tokio::test]
async fn restore_only_starts_desired_running_observed_stopped() {
    let f = fixture(false, false);
    let instances = seed_restore(&f, 2).await;
    f.store
        .set_desired_state(instances[1].uuid, DesiredState::Stopped)
        .await
        .unwrap();
    f.manager.restore().await.unwrap();
    assert!(f.fake.calls().contains(&"start vm0".into()));
    assert!(!f.fake.calls().contains(&"start vm1".into()));
}

struct SlowHypervisor {
    fake: Arc<Fake>,
    never_running: bool,
    checks: Mutex<usize>,
}

#[async_trait]
impl Hypervisor for SlowHypervisor {
    async fn create(&self, xml: &str) -> std::result::Result<(), HypervisorError> {
        self.fake.create(xml).await
    }
    async fn start(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<(), HypervisorError> {
        if self.never_running {
            Ok(())
        } else {
            self.fake.start(name, uuid).await
        }
    }
    async fn stop(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<StopResult, HypervisorError> {
        self.fake.stop(name, uuid).await
    }
    async fn reboot(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<(), HypervisorError> {
        self.fake.reboot(name, uuid).await
    }
    async fn remove(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<(), HypervisorError> {
        self.fake.remove(name, uuid).await
    }
    async fn list(&self) -> std::result::Result<Vec<DomainInfo>, HypervisorError> {
        self.fake.list().await
    }
    async fn state(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<State, HypervisorError> {
        *self.checks.lock().unwrap() += 1;
        self.fake.state(name, uuid).await
    }
}

#[tokio::test]
async fn restore_waits_for_each_batch() {
    let mut f = fixture(false, false);
    seed_restore(&f, 2).await;
    let slow = Arc::new(SlowHypervisor {
        fake: f.fake.clone(),
        never_running: false,
        checks: Mutex::new(0),
    });
    f.manager.hyp = slow.clone();
    f.manager.restore().await.unwrap();
    assert!(*slow.checks.lock().unwrap() >= 2);
}

#[tokio::test(start_paused = true)]
async fn restore_timeout_moves_on() {
    let mut f = fixture(false, false);
    seed_restore(&f, 2).await;
    f.manager.start_poll = Duration::from_millis(10);
    f.manager.start_wait = Duration::from_millis(20);
    let slow = Arc::new(SlowHypervisor {
        fake: f.fake.clone(),
        never_running: true,
        checks: Mutex::new(0),
    });
    f.manager.hyp = slow;
    let begun = tokio::time::Instant::now();
    f.manager.restore().await.unwrap();
    // Each instance waited out its timeout, then the restore moved on and
    // recorded what libvirt shows.
    assert!(begun.elapsed() >= Duration::from_millis(20));
    for row in f.store.data().instances.iter() {
        assert_eq!(row.state, State::Stopped);
    }
}

#[tokio::test]
async fn restore_clears_autostart() {
    let f = fixture(false, true);
    seed_restore(&f, 2).await;
    f.manager.restore().await.unwrap();
    assert_eq!(f.clearer.0.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn restore_nothing_to_do() {
    let f = fixture(false, false);
    f.manager.restore().await.unwrap();
    assert!(!f.fake.calls().iter().any(|call| call.starts_with("start ")));
}

#[tokio::test]
async fn restore_skips_a_row_without_a_domain() {
    // Writing `starting` for a row with no domain leaves a row that no
    // start can fix.
    let f = fixture(false, false);
    let (log, _guard) = capture_logs();
    let instances = seed_restore(&f, 1).await;
    f.fake.virsh_remove("vm0").unwrap();
    let before = f.store.data().mutations.len();

    f.manager.restore().await.unwrap();

    assert!(!f.fake.calls().contains(&"start vm0".into()));
    let data = f.store.data();
    assert!(
        !data.mutations[before..]
            .iter()
            .any(|mutation| mutation == &format!("observed {} starting", instances[0].uuid)),
        "{:?}",
        data.mutations
    );
    drop(data);
    assert!(log.text().contains("bentod reconcile"), "{}", log.text());
}

#[tokio::test]
async fn restore_skips_an_instance_that_changed_while_queued() {
    // A `stop` or `rm` that lands during an earlier start must win over
    // the list that restore read at its start.
    let mut f = fixture(false, false);
    f.manager.batch_size = 1;
    let instances = seed_restore(&f, 3).await;
    let store = f.store.clone();
    let second = instances[1].uuid;
    let third = instances[2].uuid;
    f.fake.set_hook(move |operation, name| {
        if operation == "start" && name == "vm0" {
            let mut data = store.data();
            for item in &mut data.instances {
                if item.uuid == second {
                    item.desired_state = DesiredState::Stopped;
                }
            }
            data.instances.retain(|item| item.uuid != third);
        }
        Ok(())
    });

    f.manager.restore().await.unwrap();

    let calls = f.fake.calls();
    assert!(calls.contains(&"start vm0".into()));
    assert!(!calls.contains(&"start vm1".into()), "{calls:?}");
    assert!(!calls.contains(&"start vm2".into()), "{calls:?}");
}

#[tokio::test]
async fn restore_recovers_a_stale_starting_row() {
    // A crash in the middle of an earlier restore leaves `starting` on a
    // row whose domain is shut off. The next restore must start it.
    let f = fixture(false, false);
    let instances = seed_restore(&f, 1).await;
    f.store
        .set_observed_state(instances[0].uuid, State::Starting)
        .await
        .unwrap();

    f.manager.restore().await.unwrap();

    assert!(f.fake.calls().contains(&"start vm0".into()));
    assert_eq!(
        f.store.instance(instances[0].uuid).await.unwrap().state,
        State::Running
    );
}

#[tokio::test]
async fn restore_settles_a_provisioning_row_whose_domain_exists() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    leave_provisioning(&f, &instance).await;

    f.manager.restore().await.unwrap();

    let row = f.store.instance(instance.uuid).await.unwrap();
    assert_eq!(row.state, State::Running);
    assert!(
        f.store
            .data()
            .mutations
            .contains(&format!("finish-provisioning {} running", instance.uuid))
    );
}

#[tokio::test]
async fn restore_stops_a_provisioning_row_that_has_no_domain_and_warns() {
    let f = fixture(false, false);
    let (log, _guard) = capture_logs();
    let instance = setup(&f).await;
    leave_provisioning(&f, &instance).await;
    f.fake.virsh_remove("web").unwrap();

    f.manager.restore().await.unwrap();

    let row = f.store.instance(instance.uuid).await.unwrap();
    assert_eq!(
        (row.state, row.desired_state),
        (State::Stopped, DesiredState::Stopped)
    );
    // Bento does not delete on its own.
    assert_eq!(f.store.data().instances.len(), 1);
    assert!(!f.fake.calls().iter().any(|call| call.starts_with("start ")));
    let text = log.text();
    assert!(text.contains("web") && text.contains("remove it"), "{text}");
}

#[tokio::test]
async fn restore_leaves_a_provisioning_row_whose_create_runs_in_this_process() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    leave_provisioning(&f, &instance).await;
    let _create_holds_the_lock = f.manager.lock_instance(instance.uuid).await.unwrap();

    f.manager.restore().await.unwrap();

    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Provisioning
    );
}

// ---- restore for one machine ----

#[tokio::test]
async fn restore_host_starts_a_stopped_row_on_that_machine() {
    let f = fixture(false, false);
    let instances = seed_restore(&f, 1).await;
    move_to_runner(&f);

    f.manager.restore_host(HostId(2)).await.unwrap();

    assert!(f.fake.calls().contains(&"start vm0".into()));
    assert_eq!(
        f.store.instance(instances[0].uuid).await.unwrap().state,
        State::Running
    );
    assert!(f.images.acted_on.lock().unwrap().contains(&HostId(2)));
    assert!(!f.manager.is_restoring(HostId(2)));
}

#[tokio::test]
async fn restore_host_skips_a_row_with_no_domain() {
    let f = fixture(false, false);
    let instances = seed_restore(&f, 1).await;
    move_to_runner(&f);
    f.fake.virsh_remove("vm0").unwrap();

    f.manager.restore_host(HostId(2)).await.unwrap();

    assert!(!f.fake.calls().contains(&"start vm0".into()));
    assert!(
        !f.store
            .data()
            .mutations
            .contains(&format!("observed {} starting", instances[0].uuid))
    );
}

#[tokio::test]
async fn restore_host_skips_a_row_that_the_user_stopped() {
    let f = fixture(false, false);
    let instances = seed_restore(&f, 1).await;
    move_to_runner(&f);
    f.store
        .set_desired_state(instances[0].uuid, DesiredState::Stopped)
        .await
        .unwrap();

    f.manager.restore_host(HostId(2)).await.unwrap();

    assert!(!f.fake.calls().contains(&"start vm0".into()));
}

#[tokio::test]
async fn restore_host_leaves_other_machines_alone() {
    let f = fixture(false, false);
    seed_restore(&f, 1).await;

    f.manager.restore_host(HostId(2)).await.unwrap();

    assert!(!f.fake.calls().contains(&"start vm0".into()));
}

#[tokio::test]
async fn restore_host_says_so_when_the_machine_cannot_be_reached() {
    let f = fixture(false, false);
    seed_restore(&f, 1).await;
    move_to_runner(&f);
    f.images.unreachable.lock().unwrap().push(HostId(2));

    assert!(f.manager.restore_host(HostId(2)).await.is_err());
}

#[tokio::test]
async fn restore_host_shows_starting_while_it_works() {
    let f = fixture(false, false);
    let instances = seed_restore(&f, 1).await;
    move_to_runner(&f);
    let manager = &f.manager;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (store, slot, uuid) = (f.store.clone(), seen.clone(), instances[0].uuid);
    f.fake.set_hook(move |operation, _| {
        if operation == "start" {
            let row = store
                .data()
                .instances
                .iter()
                .find(|i| i.uuid == uuid)
                .cloned();
            slot.lock().unwrap().push(row.map(|row| row.state));
        }
        Ok(())
    });

    manager.restore_host(HostId(2)).await.unwrap();

    assert_eq!(*seen.lock().unwrap(), [Some(State::Starting)]);
}

#[tokio::test]
async fn restore_leaves_a_provisioning_row_whose_create_runs_in_another_process() {
    // `sshd` creates while `serve` restarts.
    let f = fixture(false, false);
    let instance = setup(&f).await;
    leave_provisioning(&f, &instance).await;
    let sshd = another_process(&f, f.fake.clone());
    let _create_holds_the_lock = sshd.lock_instance(instance.uuid).await.unwrap();

    f.manager.restore().await.unwrap();

    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Provisioning
    );
}

#[tokio::test]
async fn two_restores_of_one_machine_start_a_vm_once() {
    let f = fixture(false, false);
    let instances = seed_restore(&f, 1).await;
    move_to_runner(&f);
    // Both calls read the queue, then wait for the lock. The one that
    // gets it second must read the row again and see `starting`.
    let held = f.manager.lock_instance(instances[0].uuid).await.unwrap();

    let (first, second, ()) = tokio::join!(
        f.manager.restore_host(HostId(2)),
        f.manager.restore_host(HostId(2)),
        async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            drop(held);
        }
    );

    first.unwrap();
    second.unwrap();
    let starts = f
        .fake
        .calls()
        .iter()
        .filter(|call| call.as_str() == "start vm0")
        .count();
    assert_eq!(starts, 1);
    assert!(!f.manager.is_restoring(HostId(2)));
}
