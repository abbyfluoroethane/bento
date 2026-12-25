use super::*;

#[tokio::test]
async fn an_action_goes_to_the_machine_that_runs_the_instance() {
    // Starting, stopping, rebooting, and removing all act on the domain,
    // and the domain is on one machine. The local
    // connection is used only for an instance that is local.
    let f = fixture(false, false);
    let instance = setup(&f).await;
    // The manager runs on host 1; move the instance to host 2.
    f.store
        .data()
        .instances
        .iter_mut()
        .for_each(|row| row.host_id = HostId(2));

    f.manager.stop(instance.uuid).await.unwrap();
    f.manager.start(instance.uuid).await.unwrap();
    f.manager.restart(instance.uuid).await.unwrap();

    assert_eq!(
        f.images.acted_on.lock().unwrap().as_slice(),
        &[HostId(2), HostId(2), HostId(2)],
        "an action reached the wrong machine"
    );
}

#[tokio::test]
async fn a_connection_starts_an_instance_on_the_machine_that_runs_it() {
    // The controller's own libvirt has no domain for an instance that runs
    // on a runner.
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    move_to_runner(&f);
    f.images.acted_on.lock().unwrap().clear();

    f.manager.start_for_connection(instance.uuid).await.unwrap();

    assert_eq!(f.images.acted_on.lock().unwrap().as_slice(), &[HostId(2)]);
    assert_eq!(f.fake.domain("web").unwrap().state, State::Running);
}

#[tokio::test]
async fn a_connection_start_keeps_the_desired_state() {
    // A connection starts the domain and does
    // not record that the user asked for it.
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();

    f.manager.start_for_connection(instance.uuid).await.unwrap();

    assert_eq!(f.fake.domain("web").unwrap().state, State::Running);
    let stored = f.store.instance(instance.uuid).await.unwrap();
    assert_eq!(stored.desired_state, DesiredState::Stopped);
}

#[tokio::test]
async fn a_local_instance_never_leaves_this_machine() {
    // The fleet is not asked at all for an instance that runs here, so a
    // single-machine deployment needs no way to reach another machine.
    let f = fixture(false, false);
    let instance = setup(&f).await;

    f.manager.stop(instance.uuid).await.unwrap();
    f.manager.start(instance.uuid).await.unwrap();

    assert!(
        f.images.acted_on.lock().unwrap().is_empty(),
        "a local action asked the fleet for a machine"
    );
}

#[tokio::test]
async fn an_action_on_an_unreachable_machine_says_so() {
    // A deployment with no runner endpoints cannot act on another
    // machine. The refusal names the instance rather than reporting a
    // missing domain, which would read as an instance that is gone.
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.store
        .data()
        .instances
        .iter_mut()
        .for_each(|row| row.host_id = HostId(2));
    f.images.unreachable.lock().unwrap().push(HostId(2));

    let error = f.manager.stop(instance.uuid).await.unwrap_err();

    assert!(
        matches!(error, Error::HostUnreachable { host_id: HostId(2) }),
        "{error:?}"
    );
}

#[tokio::test]
async fn stop_paths() {
    for forced in [false, true] {
        let f = fixture(false, false);
        let instance = setup(&f).await;
        f.fake.set_force_stop(forced);
        let got = f.manager.stop(instance.uuid).await.unwrap();
        assert_eq!(
            got,
            if forced {
                StopResult::Forced
            } else {
                StopResult::Graceful
            }
        );
    }
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    assert_eq!(
        f.manager.stop(instance.uuid).await.unwrap(),
        StopResult::AlreadyStopped
    );
}

#[tokio::test]
async fn stop_records_desired_before_wait() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.fake.set_hook(|operation, _| {
        if operation == "stop" {
            Err(HypervisorError::Remote("lost".into()))
        } else {
            Ok(())
        }
    });
    assert!(f.manager.stop(instance.uuid).await.is_err());
    let stored = f.store.instance(instance.uuid).await.unwrap();
    assert_eq!(
        (stored.desired_state, stored.state),
        (DesiredState::Stopped, State::Running)
    );
}

#[tokio::test]
async fn start_after_stop() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    f.manager.start(instance.uuid).await.unwrap();
    let stored = f.store.instance(instance.uuid).await.unwrap();
    assert_eq!(
        (stored.state, stored.desired_state),
        (State::Running, DesiredState::Running)
    );
}

#[tokio::test]
async fn restart() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.restart(instance.uuid).await.unwrap();
    assert!(f.fake.calls().contains(&"reboot web".into()));
}

#[tokio::test]
async fn remove() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    let overlay = f.manager.overlay_path(instance.uuid);
    f.manager.remove(instance.uuid).await.unwrap();
    assert!(f.fake.domain("web").is_none());
    assert!(!overlay.exists());
    let data = f.store.data();
    assert!(data.instances.is_empty());
    assert_eq!(data.released, ["web"]);
}

#[tokio::test]
async fn remove_tolerates_missing_domain() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.fake.virsh_remove("web").unwrap();
    f.manager.remove(instance.uuid).await.unwrap();
    assert!(f.store.data().instances.is_empty());
}

#[tokio::test]
async fn remove_spares_another_guest_with_the_same_name() {
    // After a database restore, an old row can carry a name that a newer
    // guest now uses in libvirt. Removing the row must not touch that guest.
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.fake.virsh_remove("web").unwrap();
    let newer = bento_hypervisor::FakeDomain {
        name: "web".into(),
        uuid: InstanceId::from_u128(0xbeef),
        xml: String::new(),
        state: State::Running,
        autostart: false,
    };
    f.fake.set_domain(newer.clone());

    assert!(f.manager.stop(instance.uuid).await.is_err());
    f.manager.remove(instance.uuid).await.unwrap();

    assert_eq!(f.fake.domain("web"), Some(newer));
    assert!(f.store.data().instances.is_empty());
}

#[tokio::test]
async fn remove_is_only_user_driven() {
    let f = fixture(false, false);
    setup(&f).await;
    f.manager.poll_once().await.unwrap();
    f.manager.restore().await.unwrap();
    f.manager.reconcile().await.unwrap();
    assert_eq!(f.store.data().instances.len(), 1);
    assert!(
        !f.fake
            .calls()
            .iter()
            .any(|call| call.starts_with("remove "))
    );
}

#[tokio::test]
async fn resize_disk_growth() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    let result = f
        .manager
        .resize(ResizeRequest {
            uuid: instance.uuid,
            vcpu: 2,
            memory_mib: 2048,
            disk_gib: 30,
            nested: false,
            apply: Apply::AtRestart,
        })
        .await
        .unwrap();
    assert_eq!(
        result,
        ResizeResult {
            hardware: HardwareState::Current,
            disk_grown: true
        }
    );
    assert_eq!(f.resizer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn resize_shrink_rejected() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    let error = f
        .manager
        .resize(ResizeRequest {
            uuid: instance.uuid,
            vcpu: 2,
            memory_mib: 2048,
            disk_gib: 10,
            nested: false,
            apply: Apply::AtRestart,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, Error::DiskShrink { .. }));
    assert!(f.resizer.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn resize_memory_edits_xml_and_requires_restart() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    let result = f
        .manager
        .resize(ResizeRequest {
            uuid: instance.uuid,
            vcpu: 4,
            memory_mib: 4096,
            disk_gib: 20,
            nested: false,
            apply: Apply::AtRestart,
        })
        .await
        .unwrap();
    assert_eq!(result.hardware, HardwareState::RestartPending);
    let xml = f.definer.xml.lock().unwrap()[0].clone();
    assert!(xml.contains(">4096<"));
    assert!(xml.contains(">4<"));
}

#[tokio::test]
async fn resize_nested_rejected_when_host_off() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    assert!(matches!(
        f.manager
            .resize(ResizeRequest {
                uuid: instance.uuid,
                vcpu: 2,
                memory_mib: 2048,
                disk_gib: 20,
                nested: true,
                apply: Apply::AtRestart,
            })
            .await,
        Err(Error::NestedUnavailable(_))
    ));
}

#[tokio::test]
async fn resize_capacity_failure_changes_nothing() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.store.data().resize_error = Some("the host has no room".into());
    assert!(
        f.manager
            .resize(ResizeRequest {
                uuid: instance.uuid,
                vcpu: 8,
                memory_mib: 8192,
                disk_gib: 40,
                nested: false,
                apply: Apply::AtRestart,
            })
            .await
            .is_err()
    );
    assert!(f.resizer.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn resize_on_another_machine_grows_the_disk_there() {
    // The controller never runs `qemu-img` for a disk on a runner.
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    move_to_runner(&f);

    f.manager.resize(grow_to_30(instance.uuid)).await.unwrap();

    assert!(
        f.resizer.calls.lock().unwrap().is_empty(),
        "the controller grew a disk that is on another machine"
    );
    assert_eq!(
        *f.images.disk_resized.lock().unwrap(),
        [format!("2 {} 30", instance.uuid)]
    );
    assert_eq!(f.store.instance(instance.uuid).await.unwrap().disk_gib, 30);
}

#[tokio::test]
async fn a_failed_disk_resize_leaves_the_row_size() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    move_to_runner(&f);
    *f.images.disk_error.lock().unwrap() = Some("runner unreachable".into());

    assert!(f.manager.resize(grow_to_30(instance.uuid)).await.is_err());

    assert_eq!(f.store.instance(instance.uuid).await.unwrap().disk_gib, 20);
}

#[tokio::test]
async fn a_failed_local_disk_resize_leaves_the_row_size() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    *f.resizer.error.lock().unwrap() = Some("qemu-img failed".into());

    assert!(f.manager.resize(grow_to_30(instance.uuid)).await.is_err());

    assert_eq!(f.store.instance(instance.uuid).await.unwrap().disk_gib, 20);
}

#[tokio::test]
async fn redefine_on_another_machine_goes_to_that_machine() {
    // A resize that needs a restart redefines the domain. The local
    // definer would put the domain on the controller.
    let f = fixture(true, false);
    let mut instance = setup(&f).await;
    move_to_runner(&f);
    instance.host_id = HostId(2);
    instance.memory_mib = 4096;

    f.manager.redefine(&instance).await.unwrap();

    assert_eq!(*f.images.redefined.lock().unwrap(), ["2 web -"]);
    assert!(f.definer.xml.lock().unwrap().is_empty());
    assert!(f.manager.overlay_path(instance.uuid).exists());
}

#[tokio::test]
async fn remove_waits_for_create() {
    // A remove waits for a create of the same instance, so no domain is
    // left without a row.
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *f.images.gate.lock().unwrap() = Some((entered.clone(), release.clone()));

    let (created, removed, ()) = tokio::join!(
        f.manager.create(request(owner, "web")),
        async {
            entered.notified().await;
            let uuid = f.store.data().instances[0].uuid;
            f.manager.remove(uuid).await
        },
        async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            release.notify_one();
        },
    );

    created.unwrap();
    removed.unwrap();
    assert!(f.fake.domain("web").is_none(), "a domain has no row");
    assert!(f.store.data().instances.is_empty());
}

#[tokio::test]
async fn resize_redefine_failure_reverts_the_row() {
    // A failed redefine must not leave the new figures in the row, or a
    // retry sees nothing to change and skips the redefine.
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    *f.definer.fail.lock().unwrap() = true;
    let request = ResizeRequest {
        uuid: instance.uuid,
        vcpu: 4,
        memory_mib: 4096,
        disk_gib: 30,
        nested: false,
        apply: Apply::AtRestart,
    };

    f.manager.resize(request.clone()).await.unwrap_err();

    let row = f.store.instance(instance.uuid).await.unwrap();
    assert_eq!((row.vcpu, row.memory_mib, row.nested), (2, 2048, false));
    // The file did grow, so the row keeps the size the file has.
    assert_eq!(row.disk_gib, 30);

    *f.definer.fail.lock().unwrap() = false;
    let retry = f.manager.resize(request).await.unwrap();
    assert_eq!(retry.hardware, HardwareState::Current);
}

#[tokio::test]
async fn two_connections_start_a_stopped_instance_without_an_error() {
    // Libvirt refuses to start a domain that already runs. The second
    // session sees a stale `stopped` row, and must not fail.
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.fake.virsh_stop("web").unwrap();
    let starts = Arc::new(Mutex::new(0_u32));
    f.fake.set_hook({
        let starts = starts.clone();
        move |operation, _| {
            if operation != "start" {
                return Ok(());
            }
            let mut starts = starts.lock().unwrap();
            *starts += 1;
            if *starts > 1 {
                Err(HypervisorError::Remote("domain is already running".into()))
            } else {
                Ok(())
            }
        }
    });

    f.manager.start_for_connection(instance.uuid).await.unwrap();
    f.manager.start_for_connection(instance.uuid).await.unwrap();

    assert_eq!(f.fake.domain("web").unwrap().state, State::Running);
}

#[tokio::test]
async fn an_action_refuses_a_provisioning_row() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    let uuid = instance.uuid;
    leave_provisioning(&f, &instance).await;
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();
    let calls = f.fake.calls().len();
    let mutations = f.store.data().mutations.len();

    assert!(is_still_provisioning(f.manager.start(uuid).await));
    assert!(is_still_provisioning(f.manager.stop(uuid).await));
    assert!(is_still_provisioning(f.manager.restart(uuid).await));
    assert!(is_still_provisioning(
        f.manager.resize(grow_to_30(uuid)).await
    ));
    assert!(is_still_provisioning(f.manager.rename(uuid, "db").await));
    assert!(is_still_provisioning(
        f.manager.copy(uuid, copy_request(owner, "clone")).await
    ));
    assert!(is_still_provisioning(
        f.manager.start_for_connection(uuid).await
    ));

    assert_eq!(f.fake.calls().len(), calls, "a refusal touched libvirt");
    assert_eq!(f.store.data().mutations.len(), mutations);
}

#[tokio::test]
async fn a_remove_works_on_a_provisioning_row_with_no_domain() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    leave_provisioning(&f, &instance).await;
    f.fake.virsh_remove("web").unwrap();

    f.manager.remove(instance.uuid).await.unwrap();

    assert!(f.store.data().instances.is_empty());
}

#[tokio::test]
async fn a_resize_above_the_vcpu_limit_changes_nothing() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    let error = f
        .manager
        .resize(ResizeRequest {
            uuid: instance.uuid,
            vcpu: 9,
            memory_mib: 2048,
            disk_gib: 30,
            nested: false,
            apply: Apply::AtRestart,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        Error::TooManyVcpu {
            requested: 9,
            limit: 8
        }
    ));
    assert_eq!(f.store.instance(instance.uuid).await.unwrap().vcpu, 2);
    assert!(f.resizer.calls.lock().unwrap().is_empty());
    assert!(f.definer.xml.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_instance_above_the_vcpu_limit_may_keep_or_lower_its_count() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.store.data().instances[0].vcpu = 64;
    // A memory change keeps the 64 that predates the limit.
    f.manager
        .resize(ResizeRequest {
            uuid: instance.uuid,
            vcpu: 64,
            memory_mib: 4096,
            disk_gib: 20,
            nested: false,
            apply: Apply::AtRestart,
        })
        .await
        .unwrap();
    // Coming down is allowed even while still above the limit.
    f.manager
        .resize(ResizeRequest {
            uuid: instance.uuid,
            vcpu: 16,
            memory_mib: 4096,
            disk_gib: 20,
            nested: false,
            apply: Apply::AtRestart,
        })
        .await
        .unwrap();
    assert_eq!(f.store.instance(instance.uuid).await.unwrap().vcpu, 16);
    // Going back up past the limit is not.
    assert!(matches!(
        f.manager
            .resize(ResizeRequest {
                uuid: instance.uuid,
                vcpu: 32,
                memory_mib: 4096,
                disk_gib: 20,
                nested: false,
                apply: Apply::AtRestart,
            })
            .await,
        Err(Error::TooManyVcpu {
            requested: 32,
            limit: 8
        })
    ));
}

#[tokio::test]
async fn the_vcpu_limit_is_configurable() {
    let f = fixture_with(|config| config.max_vcpu = 2);
    let instance = setup(&f).await;
    assert!(matches!(
        f.manager
            .resize(ResizeRequest {
                uuid: instance.uuid,
                vcpu: 3,
                memory_mib: 2048,
                disk_gib: 20,
                nested: false,
                apply: Apply::AtRestart,
            })
            .await,
        Err(Error::TooManyVcpu {
            requested: 3,
            limit: 2
        })
    ));
}

fn double_memory(uuid: InstanceId, apply: Apply) -> ResizeRequest {
    ResizeRequest {
        uuid,
        vcpu: 2,
        memory_mib: 4096,
        disk_gib: 20,
        nested: false,
        apply,
    }
}

/// The power calls libvirt got since `from`.
fn power_calls(f: &Fixture, from: usize) -> Vec<String> {
    f.fake.calls()[from..]
        .iter()
        .filter(|call| {
            ["start ", "stop ", "reboot "]
                .iter()
                .any(|op| call.starts_with(op))
        })
        .cloned()
        .collect()
}

#[tokio::test]
async fn a_restart_after_a_resize_starts_the_domain_from_off() {
    // A reboot keeps the QEMU process, and with it the old size.
    let f = fixture(true, false);
    let instance = setup(&f).await;
    let uuid = instance.uuid;
    f.manager
        .resize(double_memory(uuid, Apply::AtRestart))
        .await
        .unwrap();
    let row = f.store.instance(uuid).await.unwrap();
    assert_eq!(row.hardware, HardwareState::RestartPending);

    let from = f.fake.calls().len();
    f.manager.restart(uuid).await.unwrap();
    assert_eq!(power_calls(&f, from), ["stop web", "start web"]);
    let row = f.store.instance(uuid).await.unwrap();
    assert_eq!(
        (row.hardware, row.state, row.desired_state),
        (
            HardwareState::Current,
            State::Running,
            DesiredState::Running
        )
    );

    // Nothing waits now, so the next restart is a plain reboot.
    let from = f.fake.calls().len();
    f.manager.restart(uuid).await.unwrap();
    assert_eq!(power_calls(&f, from), ["reboot web"]);
}

#[tokio::test]
async fn a_pending_size_is_current_however_the_domain_goes_off_and_on() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    let uuid = instance.uuid;
    let resize = || f.manager.resize(double_memory(uuid, Apply::AtRestart));
    let shrink_back = async || {
        f.manager
            .resize(ResizeRequest {
                memory_mib: 2048,
                ..double_memory(uuid, Apply::AtRestart)
            })
            .await
            .unwrap();
    };
    let hardware = async || f.store.instance(uuid).await.unwrap().hardware;

    // The guest shuts itself down and the poll sees it.
    resize().await.unwrap();
    f.manager.poll_once().await.unwrap();
    assert_eq!(hardware().await, HardwareState::RestartPending, "still on");
    f.fake.virsh_stop("web").unwrap();
    f.manager.poll_once().await.unwrap();
    assert_eq!(hardware().await, HardwareState::Current);

    // The guest shuts itself down and a connection starts it before a poll.
    f.manager.start(uuid).await.unwrap();
    shrink_back().await;
    assert_eq!(hardware().await, HardwareState::RestartPending);
    f.fake.virsh_stop("web").unwrap();
    f.manager.start_for_connection(uuid).await.unwrap();
    assert_eq!(hardware().await, HardwareState::Current);
}

#[tokio::test]
async fn a_resize_of_a_stopped_instance_leaves_nothing_pending() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    let from = f.fake.calls().len();
    let result = f
        .manager
        .resize(double_memory(instance.uuid, Apply::Now))
        .await
        .unwrap();
    assert_eq!(result.hardware, HardwareState::Current);
    assert!(power_calls(&f, from).is_empty(), "it was off and stays off");
}

#[tokio::test]
async fn a_resize_can_restart_the_instance_itself() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    let from = f.fake.calls().len();
    let result = f
        .manager
        .resize(ResizeRequest {
            disk_gib: 30,
            ..double_memory(instance.uuid, Apply::Now)
        })
        .await
        .unwrap();
    assert_eq!(result.hardware, HardwareState::Current);
    assert!(result.disk_grown);
    assert_eq!(power_calls(&f, from), ["stop web", "start web"]);
    let row = f.store.instance(instance.uuid).await.unwrap();
    assert_eq!((row.memory_mib, row.disk_gib), (4096, 30));
    assert_eq!(row.state, State::Running);
}

#[tokio::test]
async fn a_refused_resize_does_not_leave_the_instance_off() {
    // Refused by a check: nothing stops.
    let f = fixture(true, false);
    let instance = setup(&f).await;
    let from = f.fake.calls().len();
    f.store.data().resize_error = Some("the host has no room".into());
    f.manager
        .resize(double_memory(instance.uuid, Apply::Now))
        .await
        .unwrap_err();
    assert!(power_calls(&f, from).is_empty());

    // Failed on the way: it starts again with its old size.
    f.store.data().resize_error = None;
    *f.definer.fail.lock().unwrap() = true;
    f.manager
        .resize(double_memory(instance.uuid, Apply::Now))
        .await
        .unwrap_err();
    assert_eq!(power_calls(&f, from), ["stop web", "start web"]);
    let row = f.store.instance(instance.uuid).await.unwrap();
    assert_eq!((row.state, row.memory_mib), (State::Running, 2048));
}

#[tokio::test]
async fn a_disk_does_not_grow_under_a_running_domain() {
    // QEMU holds the write lock of the image, so qemu-img would fail with
    // a message about locks.
    let f = fixture(true, false);
    let instance = setup(&f).await;
    let error = f
        .manager
        .resize(grow_to_30(instance.uuid))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::DiskInUse(_)), "{error:?}");
    assert!(f.resizer.calls.lock().unwrap().is_empty());
    assert_eq!(f.store.instance(instance.uuid).await.unwrap().disk_gib, 20);
}
