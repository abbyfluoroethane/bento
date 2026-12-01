use super::*;

#[tokio::test]
async fn rename_stopped_instance() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    f.manager.rename(instance.uuid, "api").await.unwrap();
    assert_eq!(f.store.instance(instance.uuid).await.unwrap().name, "api");
    assert!(
        f.definer
            .xml
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("<name>api</name>")
    );
    assert_eq!(
        f.manager.overlay_path(instance.uuid),
        f.manager
            .storage_dir
            .join(format!("{}.qcow2", instance.uuid))
    );
}

#[tokio::test]
async fn rename_running_instance_refused() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    assert!(matches!(
        f.manager.rename(instance.uuid, "api").await,
        Err(Error::RenameNeedsStop { .. })
    ));
}

#[tokio::test]
async fn rename_same_name_is_noop() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.rename(instance.uuid, "web").await.unwrap();
    assert!(f.definer.xml.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rename_row_without_domain() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.fake.remove("web").await.unwrap();
    f.manager.rename(instance.uuid, "api").await.unwrap();
    assert_eq!(f.store.instance(instance.uuid).await.unwrap().name, "api");
}

#[tokio::test]
async fn rename_without_definer_refused() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    assert!(matches!(
        f.manager.rename(instance.uuid, "api").await,
        Err(Error::NoDefiner)
    ));
}

#[tokio::test]
async fn rename_define_failure_reverts_row() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    *f.definer.fail.lock().unwrap() = true;
    assert!(f.manager.rename(instance.uuid, "api").await.is_err());
    assert_eq!(f.store.instance(instance.uuid).await.unwrap().name, "web");
}

#[tokio::test]
async fn rename_store_failure_leaves_domain() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    f.store.data().rename_error = Some("cooldown".into());
    assert!(f.manager.rename(instance.uuid, "api").await.is_err());
    assert!(f.fake.domain("web").is_some());
}

#[tokio::test]
async fn rename_on_another_machine_keeps_the_disk() {
    // Undefining through `Hypervisor::remove` on a runner deletes the disk,
    // so a rename must redefine on that machine instead (SPEC 15.6).
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    move_to_runner(&f);
    let overlay = f.manager.overlay_path(instance.uuid);
    assert!(overlay.exists());

    f.manager.rename(instance.uuid, "api").await.unwrap();

    assert!(overlay.exists(), "the rename deleted the disk");
    assert_eq!(f.store.instance(instance.uuid).await.unwrap().name, "api");
    assert_eq!(*f.images.redefined.lock().unwrap(), ["2 api web"]);
    assert!(f.fake.domain("web").is_none());
    assert_eq!(f.fake.domain("api").unwrap().uuid, instance.uuid);
    assert!(
        f.definer.xml.lock().unwrap().is_empty(),
        "the controller defined a domain that runs on another machine"
    );
}

#[tokio::test]
async fn rename_on_another_machine_reverts_the_row_when_redefine_fails() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    move_to_runner(&f);
    *f.images.error.lock().unwrap() = Some("runner unreachable".into());

    assert!(f.manager.rename(instance.uuid, "api").await.is_err());

    assert_eq!(f.store.instance(instance.uuid).await.unwrap().name, "web");
    assert!(f.manager.overlay_path(instance.uuid).exists());
    assert!(f.fake.domain("web").is_some());
}

#[tokio::test]
async fn rename_waits_for_a_concurrent_start() {
    // A start between the stopped check and the undefine of a rename
    // would power off a running guest (SPEC 10.3).
    let mut f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.stop(instance.uuid).await.unwrap();
    let gate = GateHyp::new(f.fake.clone());
    f.manager.hyp = gate.clone();
    gate.arm();

    let (renamed, _started, ()) = tokio::join!(
        f.manager.rename(instance.uuid, "api"),
        async {
            gate.entered.notified().await;
            f.manager.start(instance.uuid).await
        },
        gate.release_later(),
    );

    renamed.unwrap();
    let calls = f.fake.calls();
    assert!(
        !calls.iter().any(|call| call == "start web"),
        "a start ran while the rename held the instance: {calls:?}"
    );
}
