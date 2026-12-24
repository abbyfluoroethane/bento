use super::*;

/// Asserts that a refused copy touched nothing: no row, no file, no
/// resize on this machine, no work sent to a runner.
fn assert_copy_left_nothing(f: &Fixture, mutations_before: usize) {
    assert_eq!(f.store.data().mutations.len(), mutations_before);
    assert_eq!(f.store.data().instances.len(), 1);
    assert!(f.resizer.calls.lock().unwrap().is_empty());
    // `setup` placed the source once; a copy adds nothing.
    assert_eq!(f.images.placed_on.lock().unwrap().len(), 1);
    assert!(f.images.disk_resized.lock().unwrap().is_empty());
    assert!(f.iso.seeds.lock().unwrap().len() <= 1);
}

#[tokio::test]
async fn a_copy_of_an_instance_on_another_machine_is_refused() {
    // A copy is a file copy of the source's overlay on the source's
    // machine. The runner has no operation for that yet, so the
    // controller must refuse and never copy or resize its own paths.
    let f = fixture(false, false);
    let source = setup(&f).await;
    f.manager.stop(source.uuid).await.unwrap();
    f.store
        .data()
        .instances
        .iter_mut()
        .for_each(|instance| instance.host_id = HostId(2));
    let before = f.store.data().mutations.len();
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();
    let mut request = copy_request(owner, "clone");
    request.disk_gib = 30;

    let error = f.manager.copy(source.uuid, request).await.unwrap_err();

    assert!(
        matches!(error, Error::CopyAcrossMachines { .. }),
        "{error:?}"
    );
    assert_copy_left_nothing(&f, before);
}

#[tokio::test]
async fn a_remote_source_is_not_judged_by_a_local_domain_of_the_same_name() {
    // The domain state of a remote instance lives on its runner. A local
    // domain with the same label says nothing about it.
    let f = fixture(false, false);
    let source = setup(&f).await; // still running here
    f.store
        .data()
        .instances
        .iter_mut()
        .for_each(|instance| instance.host_id = HostId(2));
    let before = f.store.data().mutations.len();
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();

    let error = f
        .manager
        .copy(source.uuid, copy_request(owner, "clone"))
        .await
        .unwrap_err();

    assert!(
        matches!(error, Error::CopyAcrossMachines { .. }),
        "{error:?}"
    );
    assert_copy_left_nothing(&f, before);
}

#[tokio::test]
async fn a_copy_placed_on_another_machine_than_its_source_is_refused() {
    // The row would say host 2 while the overlay copy and resize ran on
    // this machine.
    let f = fixture(false, false);
    let source = setup(&f).await;
    f.manager.stop(source.uuid).await.unwrap();
    let before = f.store.data().mutations.len();
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();
    let mut request = copy_request(owner, "clone");
    request.host_id = HostId(2);
    request.disk_gib = 30;

    let error = f.manager.copy(source.uuid, request).await.unwrap_err();

    assert!(
        matches!(error, Error::CopyAcrossMachines { .. }),
        "{error:?}"
    );
    assert_copy_left_nothing(&f, before);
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
async fn copy_holds_off_an_ssh_connection_in_another_process() {
    // `sshd` starts a stopped instance for a connection. It once shared no
    // lock with the copy in `serve`, which gave a torn copy.
    let mut f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    let owner = f.store.data().users[&UserId(1)].clone();
    let sshd = another_process(&f, f.fake.clone());
    let gate = GateHyp::new(f.fake.clone());
    f.manager.hyp = gate.clone();
    gate.arm();

    let (copied, started, ()) = tokio::join!(
        f.manager.copy(instance.uuid, copy_request(owner, "web2")),
        async {
            gate.entered.notified().await;
            sshd.start_for_connection(instance.uuid).await
        },
        gate.release_later(),
    );

    copied.unwrap();
    started.unwrap();
    let calls = f.fake.calls();
    let created = calls.iter().position(|call| call == "create web2").unwrap();
    let started = calls.iter().position(|call| call == "start web").unwrap();
    assert!(created < started, "the source started mid-copy: {calls:?}");
}

#[tokio::test]
async fn a_copy_whose_source_was_started_outside_bento_is_discarded() {
    let mut f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    let owner = f.store.data().users[&UserId(1)].clone();
    let gate = GateHyp::new(f.fake.clone());
    f.manager.hyp = gate.clone();
    gate.arm();

    let (copied, ()) = tokio::join!(
        f.manager.copy(instance.uuid, copy_request(owner, "web2")),
        async {
            // The copy has seen "stopped" and has not read the disk yet.
            gate.entered.notified().await;
            f.fake.virsh_start("web").unwrap();
            gate.release.notify_one();
        },
    );

    assert!(matches!(copied, Err(Error::CopySourceRunning { .. })));
    assert_eq!(f.store.data().instances.len(), 1);
    assert!(f.fake.domain("web2").is_none());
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
