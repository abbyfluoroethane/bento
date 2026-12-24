use super::*;

#[tokio::test]
async fn new_instance() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    assert_eq!(
        (instance.state, instance.desired_state),
        (State::Running, DesiredState::Running)
    );
    assert_eq!(instance.address, Ipv4Addr::new(10, 77, 0, 2));
    assert_eq!(instance.base_checksum, Checksum::filled(0xaa));
    assert!(instance.ksm);
    let seed = f.iso.seeds.lock().unwrap()[&f.manager.seed_iso_path(instance.uuid)].clone();
    assert_eq!(
        (seed.hostname.as_str(), seed.user_name.as_str()),
        ("web", GUEST_USER)
    );
    assert_eq!(
        (seed.address_cidr.to_string(), seed.gateway.to_string()),
        ("10.77.0.2/24".to_string(), "10.77.0.1".to_string())
    );
    let domain = f.fake.domain("web").unwrap();
    assert_eq!(domain.state, State::Running);
    assert!(domain.xml.contains("bento-user-0"));
    assert!(domain.xml.contains(&instance.mac.to_string()));
}

#[tokio::test]
async fn a_new_instance_records_the_slot_its_address_came_from() {
    // Slot ownership is deployment-wide, so the address alone says which
    // machine runs the instance (SPEC 9.1). At /24 there is one
    // slot and the guest still gets a /24 address.
    let f = fixture(false, false);
    let instance = setup(&f).await;
    assert_eq!(instance.address, Ipv4Addr::new(10, 77, 0, 2));
    assert_eq!(instance.slot, Some(SlotNumber(0)));
}

#[tokio::test]
async fn a_new_instance_allocates_inside_its_machines_slot() {
    // At /25 the machine owning slot 1 hands out .129 upwards, never an
    // address from slot 0, and never the .128 subprefix boundary
    // (SPEC 9.1).
    let f = fixture(false, false);
    {
        let mut data = f.store.data();
        data.runner_prefix = 25;
        data.slots[0].owner_host_id = HostId(2);
        data.slots.push(Slot::new(SlotNumber(1), HostId(1)));
    }
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));

    let instance = f.manager.create(request(owner, "web")).await.unwrap();
    assert_eq!(instance.address, Ipv4Addr::new(10, 77, 0, 129));
    assert_eq!(instance.slot, Some(SlotNumber(1)));

    // The guest is still configured /24 and keeps the .1 gateway, so it
    // treats the whole user network as on-link (SPEC 9.3).
    let seed = f.iso.seeds.lock().unwrap()[&f.manager.seed_iso_path(instance.uuid)].clone();
    assert_eq!(
        (seed.address_cidr.to_string(), seed.gateway.to_string()),
        ("10.77.0.129/24".to_string(), "10.77.0.1".to_string())
    );
}

#[tokio::test]
async fn one_machine_keeps_using_itself_without_asking_placement() {
    // A single-machine deployment need not run a runner service, so it
    // has no health observation to place against. Asking a placement
    // question with one possible answer would make every create depend on
    // a poll that deployment does not run (SPEC 8.2).
    let f = fixture(false, false);
    f.store.data().placeable_hosts = 1;
    f.store.data().chosen_host = None; // placement would refuse if asked
    let instance = setup(&f).await;

    assert_eq!(instance.host_id, HostId(1));
    assert_eq!(f.images.placed_on.lock().unwrap().as_slice(), &[HostId(1)]);
}

#[tokio::test]
async fn a_second_machine_receives_the_instance_placement_chose() {
    // The whole point of a fleet: the create names no machine, and the
    // instance is built on the one placement picked (SPEC 8.2).
    let f = fixture(false, false);
    {
        let mut data = f.store.data();
        data.placeable_hosts = 2;
        data.chosen_host = Some(HostId(2));
        data.runner_prefix = 25;
        data.slots.push(Slot::new(SlotNumber(1), HostId(2)));
    }
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));

    let instance = f.manager.create(request(owner, "web")).await.unwrap();

    assert_eq!(
        instance.host_id,
        HostId(2),
        "the instance went to the wrong machine"
    );
    assert_eq!(
        f.images.placed_on.lock().unwrap().as_slice(),
        &[HostId(2)],
        "the work went to the wrong machine"
    );
    // The address came from the slot that machine owns, so the address
    // alone says where the instance runs (SPEC 9.1).
    assert_eq!(instance.address, Ipv4Addr::new(10, 77, 0, 129));
    assert_eq!(instance.slot, Some(SlotNumber(1)));
}

#[tokio::test]
async fn a_full_machine_does_not_refuse_a_create_bound_for_an_empty_one() {
    // Capacity belongs to a host (SPEC 8.2). Weighing a create
    // against the controller's ceiling, or against the whole
    // deployment's usage, refuses work that the machine it is bound for
    // has ample room for. That reads to a user as "the host has no room"
    // while a machine sits empty.
    let f = fixture(false, false);
    {
        let mut data = f.store.data();
        data.placeable_hosts = 2;
        data.chosen_host = Some(HostId(2));
        data.slots[0].owner_host_id = HostId(2);
        // Host 1 is nearly full; host 2 is empty and large.
        data.capacities
            .insert(HostId(1), Capacity::limited(1024, 4));
        data.capacities
            .insert(HostId(2), Capacity::limited(65_536, 512));
    }
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));

    let mut request = request(owner, "web");
    request.memory_mib = 8192;
    request.disk_gib = 40;
    let instance = f.manager.create(request).await.unwrap();

    assert_eq!(instance.host_id, HostId(2));
    // The ceiling that travelled to the store is the one of the machine
    // that will run it.
    assert_eq!(
        f.store.data().seen_capacity,
        Some(Capacity::limited(65_536, 512)),
        "the create was weighed against the wrong machine"
    );
}

#[tokio::test]
async fn a_create_is_still_refused_when_its_own_machine_is_full() {
    // The check is not weakened, only moved to the right machine.
    let f = fixture(false, false);
    f.store
        .data()
        .capacities
        .insert(HostId(1), Capacity::limited(1024, 4));
    f.store.data().create_error = Some("the host has no room".into());
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));

    let mut request = request(owner, "web");
    request.disk_gib = 40;
    let error = f.manager.create(request).await.unwrap_err();

    let message = bento_types::error_chain(&error);
    assert!(message.contains("no room"), "{message}");
    assert_eq!(
        f.store.data().seen_capacity,
        Some(Capacity::limited(1024, 4))
    );
}

#[tokio::test]
async fn a_create_that_no_machine_can_take_is_refused() {
    // Placement refuses and names why. Nothing is written: no row, no
    // address, and no work sent anywhere.
    let f = fixture(false, false);
    {
        let mut data = f.store.data();
        data.placeable_hosts = 2;
        data.chosen_host = None;
    }
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));

    let error = f.manager.create(request(owner, "web")).await.unwrap_err();

    let message = bento_types::error_chain(&error);
    assert!(message.contains("no machine"), "{message}");
    assert!(f.store.data().instances.is_empty());
    assert!(f.images.placed_on.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failure_on_the_far_machine_leaves_no_row_behind() {
    // The machine cleans up its own files and reports why. This side
    // removes the row, which is the only thing it can reach
    // (SPEC 15.6).
    let f = fixture(false, false);
    {
        let mut data = f.store.data();
        data.placeable_hosts = 2;
        data.chosen_host = Some(HostId(2));
        data.slots[0].owner_host_id = HostId(2);
    }
    *f.images.error.lock().unwrap() = Some("no room on that machine".into());
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));

    let error = f.manager.create(request(owner, "web")).await.unwrap_err();

    let message = bento_types::error_chain(&error);
    assert!(message.contains("no room on that machine"), "{message}");
    assert!(f.store.data().instances.is_empty(), "the row survived");
    assert!(f.fake.domain("web").is_none());
}

#[tokio::test]
async fn a_machine_with_no_slot_cannot_take_an_instance() {
    // A machine that has joined the fleet but has not been given a slot
    // has no address range, so placement onto it is refused rather than
    // silently borrowing another machine's addresses (SPEC 9.1).
    let f = fixture(false, false);
    f.store.data().slots[0].owner_host_id = HostId(2);
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));

    let error = f.manager.create(request(owner, "web")).await.unwrap_err();
    assert!(
        matches!(error, Error::NoSlotForHost { host_id: HostId(1) }),
        "{error:?}"
    );
    assert!(f.store.data().mutations.is_empty());
}

#[tokio::test]
async fn a_draining_slot_takes_no_new_address() {
    // Draining keeps the owner authoritative but permits no new
    // allocation (SPEC 9.1).
    let f = fixture(false, false);
    f.store.data().slots[0].state = SlotState::Draining;
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));

    let error = f.manager.create(request(owner, "web")).await.unwrap_err();
    assert!(
        matches!(error, Error::NoSlotForHost { host_id: HostId(1) }),
        "{error:?}"
    );
}

#[tokio::test]
async fn new_from_a_retired_image_is_refused() {
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    f.store
        .data()
        .images
        .get_mut("debian-13")
        .unwrap()
        .sources
        .clear();

    let error = f.manager.create(request(owner, "web")).await.unwrap_err();
    assert!(matches!(error, Error::ImageRetired(_)), "{error:?}");
}

#[tokio::test]
async fn new_addresses_advance() {
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    let first = f
        .manager
        .create(request(owner.clone(), "one"))
        .await
        .unwrap();
    let second = f.manager.create(request(owner, "two")).await.unwrap();
    assert_eq!(
        (first.address.to_string(), second.address.to_string()),
        ("10.77.0.2".to_string(), "10.77.0.3".to_string())
    );
    assert_ne!(first.mac, second.mac);
}

#[tokio::test]
async fn new_validation() {
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    let mut cases = Vec::new();
    let mut r = request(owner.clone(), "");
    cases.push(r);
    r = request(owner.clone(), "x");
    r.image_name.clear();
    cases.push(r);
    r = request(owner.clone(), "x");
    r.vcpu = 0;
    cases.push(r);
    r = request(owner, "x");
    r.disk_gib = 0;
    cases.push(r);
    for case in cases {
        assert!(f.manager.create(case).await.is_err());
    }
    assert!(f.store.data().instances.is_empty());
}

#[tokio::test]
async fn new_nested_rejected_when_host_off() {
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "a", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    let mut r = request(owner, "lab");
    r.nested = true;
    let error = f.manager.create(r).await.unwrap_err();
    assert!(matches!(error, Error::NestedUnavailable(_)));
    assert!(error.to_string().contains("kvm_intel.nested=1"));
}

#[tokio::test]
async fn new_nested_allowed_when_host_on() {
    let mut f = fixture(false, false);
    f.manager.nested = Arc::new(FixedNested(NestedState::On(PathBuf::from("nested"))));
    let owner = f.store.add_user(UserId(1), "a", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    let mut r = request(owner, "lab");
    r.nested = true;
    f.manager.create(r).await.unwrap();
    assert!(
        f.fake
            .domain("lab")
            .unwrap()
            .xml
            .contains("host-passthrough")
    );
}

#[tokio::test]
async fn new_without_a_version_on_the_only_machine_says_what_is_missing() {
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "a", "10.77.0.0/24");
    f.store.add_image(None);

    let error = f.manager.create(request(owner, "web")).await.unwrap_err();

    assert!(
        matches!(error, Error::NoImageOnHost { arch: None, .. }),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "this machine holds no version of debian-13; run fetch-images"
    );
    assert!(f.store.data().instances.is_empty());
}

#[tokio::test]
async fn new_asking_for_another_architecture_on_a_single_machine_is_refused() {
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "a", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    let mut r = request(owner, "web");
    r.arch = Some(Arch::Aarch64);

    let error = f.manager.create(r).await.unwrap_err();

    assert_eq!(
        error.to_string(),
        "this machine holds no aarch64 version of debian-13; run fetch-images"
    );
}

#[tokio::test]
async fn new_is_backed_by_the_chosen_machines_own_version_and_records_its_architecture() {
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "a", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    f.store.hold(HostId(2), 0xbb, Arch::Aarch64);
    {
        let mut data = f.store.data();
        data.placeable_hosts = 2;
        data.chosen_host = Some(HostId(2));
        data.slots[0].owner_host_id = HostId(2);
    }

    let instance = f.manager.create(request(owner, "web")).await.unwrap();

    assert_eq!(instance.host_id, HostId(2));
    assert_eq!(instance.base_checksum, Checksum::filled(0xbb));
    assert_eq!(instance.arch, Arch::Aarch64);
    // The domain is defined for the instance's architecture, not the
    // controller's.
    let xml = &f.fake.domain("web").unwrap().xml;
    assert!(xml.contains("aarch64"), "{xml}");
}

#[tokio::test]
async fn new_refuses_a_disk_smaller_than_the_image() {
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "a", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    let mut r = request(owner, "web");
    r.disk_gib = 1;

    let error = f.manager.create(r).await.unwrap_err();

    assert_eq!(
        error.to_string(),
        "disk must be at least 2 GiB for debian-13"
    );
    assert!(f.store.data().instances.is_empty());
}

#[tokio::test]
async fn new_capacity_error_stops_everything() {
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "a", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    f.store.data().create_error = Some("the host has no room".into());
    assert!(f.manager.create(request(owner, "web")).await.is_err());
    assert!(f.images.calls.lock().unwrap().is_empty());
    assert!(f.fake.calls().is_empty());
}

#[tokio::test]
async fn create_and_resize_hand_the_store_the_configured_capacity() {
    // The store runs the check inside its own transaction, so the only
    // thing the manager can get wrong is the number it passes (SPEC 8.1).
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "a", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    f.manager.create(request(owner, "web")).await.unwrap();
    assert_eq!(f.store.data().seen_capacity, Some(TEST_CAPACITY));

    f.store.data().seen_capacity = None;
    let uuid = f.store.data().instances[0].uuid;
    f.manager
        .resize(ResizeRequest {
            uuid,
            vcpu: 2,
            memory_mib: 2048,
            disk_gib: 20,
            nested: false,
            apply: Apply::AtRestart,
        })
        .await
        .unwrap();
    assert_eq!(f.store.data().seen_capacity, Some(TEST_CAPACITY));
}

#[tokio::test]
async fn new_unwind() {
    for point in ["overlay", "iso", "domain"] {
        let f = fixture(false, false);
        let owner = f.store.add_user(UserId(1), "a", "10.77.0.0/24");
        f.store.add_image(Some(0xaa));
        match point {
            "overlay" => *f.images.error.lock().unwrap() = Some("exploded".into()),
            "iso" => *f.iso.error.lock().unwrap() = Some("exploded".into()),
            _ => f.fake.set_hook(|operation, _| {
                if operation == "create" {
                    Err(HypervisorError::Remote("exploded".into()))
                } else {
                    Ok(())
                }
            }),
        }
        assert!(f.manager.create(request(owner, "web")).await.is_err());
        assert!(f.store.data().instances.is_empty());
        assert!(f.iso.seeds.lock().unwrap().is_empty());
        assert!(f.fake.domain("web").is_none());
    }
}

#[tokio::test]
async fn a_lost_reply_from_a_runner_does_not_leave_a_domain_without_a_row() {
    // The runner can finish a create after the controller gave up on its
    // reply. Deleting the row then leaves a running domain that nothing
    // owns (SPEC 14.4).
    let f = fixture(false, false);
    place_on_runner(&f);
    *f.images.lose_reply.lock().unwrap() = true;
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));

    f.manager.create(request(owner, "web")).await.unwrap_err();

    assert!(f.fake.domain("web").is_none(), "a domain has no row");
    assert!(f.store.data().instances.is_empty());
}

#[tokio::test]
async fn an_unreachable_runner_keeps_the_row_of_a_failed_create() {
    // Bento must not erase the only record of a domain that may exist
    // (SPEC 14.4).
    let f = fixture(false, false);
    place_on_runner(&f);
    *f.images.error.lock().unwrap() = Some("timed out".into());
    f.images.unreachable.lock().unwrap().push(HostId(2));
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));

    let error = f.manager.create(request(owner, "web")).await.unwrap_err();

    let message = bento_types::error_chain(&error);
    assert!(message.contains("timed out"), "{message}");
    assert!(matches!(error, Error::RowKept { .. }), "{error:?}");
    assert_eq!(f.store.data().instances.len(), 1);
}

#[tokio::test]
async fn a_failed_create_never_removes_a_domain_that_is_not_its_own() {
    // A domain with the same name and another UUID is not ours to remove.
    let f = fixture(false, false);
    place_on_runner(&f);
    f.fake.set_domain(FakeDomain {
        name: "web".into(),
        uuid: "ffffffff-ffff-4fff-8fff-ffffffffffff".parse().unwrap(),
        xml: String::new(),
        state: State::Running,
        autostart: false,
    });
    *f.images.error.lock().unwrap() = Some("no room".into());
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));

    f.manager.create(request(owner, "web")).await.unwrap_err();

    assert!(f.fake.domain("web").is_some());
    assert!(f.store.data().instances.is_empty());
}

// ---- the `provisioning` state (SPEC 14.4) ----

#[tokio::test]
async fn a_create_holds_the_row_provisioning_until_it_ends() {
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *f.images.gate.lock().unwrap() = Some((entered.clone(), release.clone()));

    let (created, ()) = tokio::join!(f.manager.create(request(owner, "web")), async {
        entered.notified().await;
        let row = f.store.data().instances[0].clone();
        assert_eq!(
            (row.state, row.desired_state),
            (State::Provisioning, DesiredState::Running)
        );
        release.notify_one();
    });

    let instance = created.unwrap();
    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Running
    );
    assert!(
        f.store
            .data()
            .mutations
            .contains(&format!("finish-provisioning {} running", instance.uuid))
    );
}

#[tokio::test]
async fn a_kept_row_is_a_plain_stopped_instance_that_restore_does_not_start() {
    // A failed create on a machine that cannot be reached keeps its row
    // (SPEC 14.4). The row must not be started by a later restore,
    // and the user must be able to remove it.
    let f = fixture(false, false);
    place_on_runner(&f);
    *f.images.error.lock().unwrap() = Some("timed out".into());
    f.images.unreachable.lock().unwrap().push(HostId(2));
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    f.manager.create(request(owner, "web")).await.unwrap_err();
    let row = f.store.data().instances[0].clone();
    assert_eq!(
        (row.state, row.desired_state),
        (State::Stopped, DesiredState::Stopped)
    );

    f.images.unreachable.lock().unwrap().clear();
    f.manager.restore_host(HostId(2)).await.unwrap();
    assert!(!f.fake.calls().iter().any(|call| call.starts_with("start ")));
    f.manager.remove(row.uuid).await.unwrap();
    assert!(f.store.data().instances.is_empty());
}

#[tokio::test]
async fn a_create_above_the_vcpu_limit_is_refused_before_any_work() {
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    let mut request = request(owner, "web");
    request.vcpu = bento_config::defaults::MAX_VCPU + 1;
    let error = f.manager.create(request).await.unwrap_err();
    assert!(matches!(
        error,
        Error::TooManyVcpu {
            requested: 9,
            limit: 8
        }
    ));
    assert!(f.store.data().instances.is_empty());
    assert!(f.fake.domain("web").is_none());
}
