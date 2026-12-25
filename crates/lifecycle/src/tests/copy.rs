use super::*;

/// A stopped `web` on machine 2, which owns the second slot, and its owner.
/// This machine owns the first slot.
async fn source_on_runner(f: &Fixture) -> (Instance, User) {
    let source = setup(f).await;
    f.manager.stop(source.uuid).await.unwrap();
    move_to_runner(f);
    {
        let mut data = f.store.data();
        data.runner_prefix = 25;
        data.slots.push(Slot::new(SlotNumber(1), HostId(2)));
    }
    tokio::fs::write(f.manager.overlay_path(source.uuid), b"guest data")
        .await
        .unwrap();
    let source = f.store.instance(source.uuid).await.unwrap();
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();
    (source, owner)
}

fn runner_disk(f: &Fixture, uuid: InstanceId) -> PathBuf {
    f.images.runner_dir().join(format!("{uuid}.qcow2"))
}

/// Asserts that this machine made no file for a copy that ran elsewhere.
fn assert_nothing_here(f: &Fixture, uuid: InstanceId) {
    assert!(!f.manager.overlay_path(uuid).exists());
    assert!(!f.manager.seed_iso_path(uuid).exists());
    assert!(f.resizer.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_copy_of_an_instance_on_another_machine_is_built_there() {
    let f = fixture(false, false);
    let (source, owner) = source_on_runner(&f).await;

    // The request names this machine, as every request does.
    let request = copy_request(owner, "clone");
    assert_eq!(request.host_id, HostId(1));
    let clone = f.manager.copy(source.uuid, request).await.unwrap();

    assert_eq!(clone.host_id, HostId(2));
    assert_eq!(clone.arch, source.arch);
    assert_eq!(clone.base_checksum, source.base_checksum);
    assert_ne!(clone.uuid, source.uuid);
    assert_ne!(clone.mac, source.mac);
    assert_ne!(clone.address, source.address);
    // The upper half of the /24 is the slot of machine 2.
    assert_eq!(clone.slot, Some(SlotNumber(1)));
    assert!(clone.address.octets()[3] >= 128, "{}", clone.address);
    assert_eq!(f.store.instance(clone.uuid).await.unwrap(), clone);
    assert_eq!(clone.state, State::Running);

    assert_eq!(
        std::fs::read(runner_disk(&f, clone.uuid)).unwrap(),
        b"guest data"
    );
    assert_nothing_here(&f, clone.uuid);
    let sent = f.images.copied.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].source.uuid, source.uuid);
    assert_eq!(sent[0].provision.host_id, HostId(2));
    assert_eq!(sent[0].provision.seed.hostname, "clone");
    assert_eq!(sent[0].provision.seed.instance_id, clone.uuid);
}

#[tokio::test]
async fn a_running_source_on_another_machine_is_refused() {
    let f = fixture(false, false);
    let (source, owner) = source_on_runner(&f).await;
    f.fake.start("web", source.uuid).await.unwrap();

    let error = f
        .manager
        .copy(source.uuid, copy_request(owner, "clone"))
        .await
        .unwrap_err();

    assert!(
        matches!(error, Error::CopySourceRunning { .. }),
        "{error:?}"
    );
    // The state came from the machine that has the domain.
    assert!(f.images.acted_on.lock().unwrap().contains(&HostId(2)));
    assert!(f.images.copied.lock().unwrap().is_empty());
    assert_eq!(f.store.data().instances.len(), 1);
}

#[tokio::test]
async fn a_copy_stays_with_its_source_whatever_machine_the_request_names() {
    let f = fixture(false, false);
    let source = setup(&f).await;
    f.manager.stop(source.uuid).await.unwrap();
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();
    let mut request = copy_request(owner, "clone");
    request.host_id = HostId(2);

    let clone = f.manager.copy(source.uuid, request).await.unwrap();

    assert_eq!(clone.host_id, HostId(1));
    assert!(f.manager.overlay_path(clone.uuid).exists());
    assert!(f.images.copied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_remote_copy_can_grow_its_disk_but_not_shrink_it() {
    let f = fixture(false, false);
    let (source, owner) = source_on_runner(&f).await;
    let mut request = copy_request(owner, "clone");
    request.disk_gib = 10;
    assert!(matches!(
        f.manager.copy(source.uuid, request.clone()).await,
        Err(Error::DiskShrink { .. })
    ));

    request.disk_gib = 30;
    let clone = f.manager.copy(source.uuid, request).await.unwrap();

    assert_eq!(clone.disk_gib, 30);
    assert_nothing_here(&f, clone.uuid);
    assert_eq!(f.store.instance(source.uuid).await.unwrap(), source);
    let sent = f.images.copied.lock().unwrap();
    assert_eq!(sent[0].provision.instance.disk_gib, 30);
    assert_eq!(sent[0].source.disk_gib, 20);
}

#[tokio::test]
async fn a_failed_remote_copy_leaves_nothing_and_keeps_the_source() {
    let f = fixture(false, false);
    let (source, owner) = source_on_runner(&f).await;
    *f.images.error.lock().unwrap() = Some("no space left".into());

    let error = f
        .manager
        .copy(source.uuid, copy_request(owner, "clone"))
        .await
        .unwrap_err();

    assert!(
        bento_types::error_chain(&error).contains("no space left"),
        "{error:?}"
    );
    assert_eq!(f.store.data().instances, std::slice::from_ref(&source));
    assert!(f.fake.domain("clone").is_none());
    assert!(f.fake.domain("web").is_some());
    assert_eq!(
        std::fs::read(f.manager.overlay_path(source.uuid)).unwrap(),
        b"guest data"
    );
}

#[tokio::test]
async fn a_copy_that_ends_after_the_timeout_leaves_no_domain_without_a_row() {
    // The machine lists no domain when the controller gives up, and has one
    // a moment later.
    let f = fixture(false, false);
    let (source, owner) = source_on_runner(&f).await;
    *f.images.copy_times_out.lock().unwrap() = true;

    f.manager
        .copy(source.uuid, copy_request(owner, "clone"))
        .await
        .unwrap_err();

    assert!(f.fake.domain("clone").is_none(), "a domain has no row");
    assert_eq!(f.store.data().instances.len(), 1);
}

#[tokio::test]
async fn a_late_copy_that_cannot_be_removed_keeps_its_row() {
    let f = fixture(false, false);
    let (source, owner) = source_on_runner(&f).await;
    *f.images.copy_times_out.lock().unwrap() = true;
    // The state check still answers; only the clean-up fails.
    f.images
        .discard_fails
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let error = f
        .manager
        .copy(source.uuid, copy_request(owner, "clone"))
        .await
        .unwrap_err();

    assert!(matches!(error, Error::RowKept { .. }), "{error:?}");
    assert!(f.fake.domain("clone").is_some());
    let data = f.store.data();
    let row = data
        .instances
        .iter()
        .find(|row| row.name == "clone")
        .unwrap();
    assert_eq!(row.desired_state, DesiredState::Stopped);
}

#[tokio::test]
async fn copy_instance() {
    let f = fixture(false, false);
    let source = setup(&f).await;
    f.manager.stop(source.uuid).await.unwrap();
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();
    // A retired image still backs the instances that already use it.
    f.store
        .data()
        .images
        .get_mut("debian-13")
        .unwrap()
        .sources
        .clear();
    let clone = f
        .manager
        .copy(source.uuid, copy_request(owner, "clone"))
        .await
        .unwrap();
    assert_ne!(clone.uuid, source.uuid);
    assert_eq!(clone.base_checksum, source.base_checksum);
    assert_eq!(clone.arch, source.arch);
    assert_eq!(
        tokio::fs::read(f.manager.overlay_path(clone.uuid))
            .await
            .unwrap(),
        b"overlay"
    );
    let seed = f.iso.seeds.lock().unwrap()[&f.manager.seed_iso_path(clone.uuid)].clone();
    assert_eq!(seed.instance_id, clone.uuid);
    assert_eq!(seed.hostname, "clone");
}

#[tokio::test]
async fn copy_running_source_refused() {
    let f = fixture(false, false);
    let source = setup(&f).await;
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();
    assert!(matches!(
        f.manager
            .copy(source.uuid, copy_request(owner, "clone"))
            .await,
        Err(Error::CopySourceRunning { .. })
    ));
}

#[tokio::test]
async fn copy_disk_shrink_refused() {
    let f = fixture(false, false);
    let source = setup(&f).await;
    f.manager.stop(source.uuid).await.unwrap();
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();
    let mut request = copy_request(owner, "clone");
    request.disk_gib = 10;
    assert!(matches!(
        f.manager.copy(source.uuid, request).await,
        Err(Error::DiskShrink { .. })
    ));
}

#[tokio::test]
async fn copy_grows_disk() {
    let f = fixture(false, false);
    let source = setup(&f).await;
    f.manager.stop(source.uuid).await.unwrap();
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();
    let mut request = copy_request(owner, "clone");
    request.disk_gib = 30;
    let clone = f.manager.copy(source.uuid, request).await.unwrap();
    assert_eq!(
        f.resizer.calls.lock().unwrap().as_slice(),
        &[(f.manager.overlay_path(clone.uuid), 30)]
    );
}

#[tokio::test]
async fn copy_unwind_on_create_failure() {
    let f = fixture(false, false);
    let source = setup(&f).await;
    f.manager.stop(source.uuid).await.unwrap();
    f.fake.set_hook(|operation, name| {
        if operation == "create" && name == "clone" {
            Err(HypervisorError::Remote("create failed".into()))
        } else {
            Ok(())
        }
    });
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();
    assert!(
        f.manager
            .copy(source.uuid, copy_request(owner, "clone"))
            .await
            .is_err()
    );
    assert_eq!(f.store.data().instances.len(), 1);
    // Only the source's overlay is left in the storage directory.
    let overlays = std::fs::read_dir(&f.manager.storage_dir)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|e| e == "qcow2")
        })
        .count();
    assert_eq!(overlays, 1);
}

#[tokio::test]
async fn copy_waits_for_a_concurrent_start_of_the_source() {
    // A start of the source while its disk is copied gives a torn copy.
    let mut f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    let owner = f.store.data().users[&UserId(1)].clone();
    let gate = GateHyp::new(f.fake.clone());
    f.manager.hyp = gate.clone();
    gate.arm();

    let (copied, _started, ()) = tokio::join!(
        f.manager.copy(instance.uuid, copy_request(owner, "web2")),
        async {
            gate.entered.notified().await;
            f.manager.start(instance.uuid).await
        },
        gate.release_later(),
    );

    copied.unwrap();
    let calls = f.fake.calls();
    let created = calls.iter().position(|call| call == "create web2").unwrap();
    let started = calls.iter().position(|call| call == "start web").unwrap();
    assert!(created < started, "the source started mid-copy: {calls:?}");
}

#[tokio::test]
async fn a_copy_holds_the_row_provisioning_until_it_ends() {
    let f = fixture(false, false);
    let source = setup(&f).await;
    f.manager.stop(source.uuid).await.unwrap();
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();
    let seen = Arc::new(Mutex::new(None));
    let store = f.store.clone();
    let slot = seen.clone();
    f.fake.set_hook(move |operation, _| {
        if operation == "create" {
            *slot.lock().unwrap() = store.data().instances.last().map(|row| row.state);
        }
        Ok(())
    });

    let clone = f
        .manager
        .copy(source.uuid, copy_request(owner, "clone"))
        .await
        .unwrap();

    assert_eq!(*seen.lock().unwrap(), Some(State::Provisioning));
    assert_eq!(
        f.store.instance(clone.uuid).await.unwrap().state,
        State::Running
    );
}

#[tokio::test]
async fn a_copy_above_the_vcpu_limit_is_refused() {
    let f = fixture(false, false);
    let source = setup(&f).await;
    f.manager.stop(source.uuid).await.unwrap();
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();
    let mut request = copy_request(owner, "clone");
    request.vcpu = 64;
    assert!(matches!(
        f.manager.copy(source.uuid, request).await,
        Err(Error::TooManyVcpu {
            requested: 64,
            limit: 8
        })
    ));
    assert_eq!(f.store.data().instances.len(), 1);
}
