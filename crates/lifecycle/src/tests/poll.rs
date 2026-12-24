use super::*;

#[tokio::test]
async fn reconcile() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.fake.set_domain(FakeDomain {
        name: "orphan-domain".into(),
        uuid: InstanceId::from_u128(0xd0),
        xml: String::new(),
        state: State::Stopped,
        autostart: false,
    });
    let mut row = instance;
    row.uuid = InstanceId::from_u128(0xa0);
    row.name = "orphan-row".into();
    f.store.data().instances.push(row.clone());
    let report = f.manager.reconcile().await.unwrap();
    assert_eq!(
        report.domains_without_rows[0].uuid,
        InstanceId::from_u128(0xd0)
    );
    assert!(
        report
            .rows_without_domains
            .iter()
            .any(|item| item.uuid == InstanceId::from_u128(0xa0))
    );
}

#[tokio::test]
async fn reconcile_reports_and_never_mutates() {
    let f = fixture(false, false);
    setup(&f).await;
    let before = f.store.data().mutations.clone();
    f.manager.reconcile().await.unwrap();
    assert_eq!(f.store.data().mutations, before);
    assert!(
        !f.fake
            .calls()
            .iter()
            .any(|call| call.starts_with("remove "))
    );
}

#[tokio::test]
async fn reconcile_empty() {
    let f = fixture(false, false);
    setup(&f).await;
    assert!(f.manager.reconcile().await.unwrap().is_empty());
}

#[tokio::test]
async fn reconcile_ignores_instances_on_other_hosts() {
    let f = fixture(false, false);
    let local = setup(&f).await;
    let mut remote = local;
    remote.uuid = InstanceId::from_u128(0xee);
    remote.name = "remote".into();
    remote.host_id = HostId(2);
    f.store.data().instances.push(remote);

    let report = f.manager.reconcile().await.unwrap();
    assert!(report.rows_without_domains.is_empty());
}

#[tokio::test]
async fn poll_once_updates_observed_state() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.fake.stop("web").await.unwrap();
    f.manager.poll_once().await.unwrap();
    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Stopped
    );
}

#[tokio::test(start_paused = true)]
async fn poll_once_finishes_first_boot() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    assert!(f.manager.seed_iso_path(instance.uuid).exists());
    // Four polls over 90 s are not enough. The fifth, 120 s after the
    // first, finishes the cleanup (SPEC 14.7).
    for _ in 0..4 {
        f.manager.poll_once().await.unwrap();
        assert!(seed_present(&f, &instance));
        tokio::time::advance(Duration::from_secs(30)).await;
    }
    f.manager.poll_once().await.unwrap();
    assert!(!seed_present(&f, &instance));
    assert!(!f.definer.xml.lock().unwrap()[0].contains("seed.iso"));
}

#[tokio::test(start_paused = true)]
async fn running_for_less_than_two_minutes_keeps_the_seed() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.poll_once().await.unwrap();
    tokio::time::advance(FIRST_BOOT_SETTLE - Duration::from_secs(1)).await;
    f.manager.poll_once().await.unwrap();
    assert!(seed_present(&f, &instance));
    assert!(f.definer.xml.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_stop_between_two_polls_starts_the_first_boot_time_again() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.poll_once().await.unwrap();
    tokio::time::advance(Duration::from_secs(90)).await;
    // The guest stops before cloud-init is known to have read the seed.
    f.fake.stop("web").await.unwrap();
    f.manager.poll_once().await.unwrap();
    f.fake.start("web").await.unwrap();
    tokio::time::advance(Duration::from_secs(60)).await;
    f.manager.poll_once().await.unwrap(); // the time starts here
    tokio::time::advance(Duration::from_secs(60)).await;
    f.manager.poll_once().await.unwrap();
    assert!(seed_present(&f, &instance), "only 60 s of unbroken running");
    tokio::time::advance(Duration::from_secs(60)).await;
    f.manager.poll_once().await.unwrap();
    assert!(!seed_present(&f, &instance));
}

#[tokio::test(start_paused = true)]
async fn a_domain_that_is_not_listed_starts_the_first_boot_time_again() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.poll_once().await.unwrap();
    tokio::time::advance(Duration::from_secs(100)).await;
    let domain = f.fake.domain("web").unwrap();
    f.fake.remove("web").await.unwrap();
    f.manager.poll_once().await.unwrap();
    f.fake.set_domain(domain);
    tokio::time::advance(Duration::from_secs(100)).await;
    f.manager.poll_once().await.unwrap();
    assert!(seed_present(&f, &instance));
}

#[tokio::test]
async fn poll_once_skips_first_boot_while_stopped() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.fake.stop("web").await.unwrap();
    f.manager.poll_once().await.unwrap();
    assert!(f.manager.seed_iso_path(instance.uuid).exists());
}

#[tokio::test(start_paused = true)]
async fn a_finished_cleanup_drops_the_first_boot_entry() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.poll_once().await.unwrap();
    assert!(matches!(
        lock(&f.manager.settle).get(instance.uuid),
        crate::state::SeedSettle::Waiting { .. }
    ));
    tokio::time::advance(FIRST_BOOT_SETTLE).await;
    f.manager.poll_once().await.unwrap();
    assert_eq!(
        lock(&f.manager.settle).get(instance.uuid),
        crate::state::SeedSettle::Untracked
    );
}

#[tokio::test]
async fn a_remove_drops_the_first_boot_entry() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.poll_once().await.unwrap();
    f.manager.remove(instance.uuid).await.unwrap();
    assert_eq!(
        lock(&f.manager.settle).get(instance.uuid),
        crate::state::SeedSettle::Untracked
    );
}

#[tokio::test]
async fn first_boot_without_definer_still_deletes_iso() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    let (log, _guard) = capture_logs();
    assert!(f.manager.finish_first_boot(&instance).await.unwrap());
    assert!(!f.manager.seed_iso_path(instance.uuid).exists());
    assert!(log.text().contains("cannot redefine"), "{}", log.text());
}

#[tokio::test]
async fn run_poller_polls_on_interval() {
    let mut f = fixture(false, false);
    f.manager.poll_every = Duration::from_millis(10);
    setup(&f).await;
    let (send, receive) = tokio::sync::oneshot::channel();
    let poller = f.manager.run_poller(async {
        let _ = receive.await;
    });
    tokio::pin!(poller);
    tokio::select! { _ = &mut poller => panic!("stopped early"), _ = tokio::time::sleep(Duration::from_millis(35)) => {} }
    send.send(()).unwrap();
    poller.await;
    assert!(
        f.fake
            .calls()
            .iter()
            .filter(|call| call.as_str() == "list ")
            .count()
            >= 1
    );
}

#[tokio::test(start_paused = true)]
async fn first_boot_cleanup_uses_the_current_row() {
    // The poller holds a row from before a resize. Building the XML from
    // it put the old size back (SPEC 14.7, 11.1).
    let f = fixture(true, false);
    let stale = setup(&f).await;
    f.manager
        .resize(ResizeRequest {
            uuid: stale.uuid,
            vcpu: 4,
            memory_mib: 4096,
            disk_gib: 20,
            nested: false,
            apply: Apply::AtRestart,
        })
        .await
        .unwrap();

    f.manager.poll_once().await.unwrap();
    tokio::time::advance(FIRST_BOOT_SETTLE).await;
    f.manager.poll_once().await.unwrap();

    let xml = f.definer.xml.lock().unwrap().last().unwrap().clone();
    assert!(xml.contains(">4096<"), "{xml}");
}

#[tokio::test]
async fn poll_once_marks_a_row_without_a_domain_stopped() {
    // Libvirt is authoritative (SPEC 14.6). A row whose domain is gone must
    // not stay running.
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.fake.remove("web").await.unwrap();

    f.manager.poll_once().await.unwrap();

    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Stopped
    );
}

#[tokio::test]
async fn poll_does_not_downgrade_starting() {
    // While restore starts instances, the user sees `starting` (SPEC
    // 11.2). A poll that finds the domain still shut off must not undo it.
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.fake.stop("web").await.unwrap();
    f.store
        .set_observed_state(instance.uuid, State::Starting)
        .await
        .unwrap();
    set_restoring(&f, true);

    f.manager.poll_once().await.unwrap();
    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Starting
    );

    // The protection ends with the restore, so nothing stays stuck.
    set_restoring(&f, false);
    f.manager.poll_once().await.unwrap();
    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Stopped
    );
}

#[tokio::test]
async fn poll_corrects_a_starting_row_without_a_domain() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.fake.remove("web").await.unwrap();
    f.store
        .set_observed_state(instance.uuid, State::Starting)
        .await
        .unwrap();
    set_restoring(&f, true);

    f.manager.poll_once().await.unwrap();

    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Stopped
    );
}

#[tokio::test(start_paused = true)]
async fn poll_leaves_a_provisioning_row_alone() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    leave_provisioning(&f, &instance).await;

    // The domain exists and runs: no state write, no first-boot timer.
    f.manager.poll_once().await.unwrap();
    tokio::time::advance(FIRST_BOOT_SETTLE).await;
    f.manager.poll_once().await.unwrap();
    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Provisioning
    );
    assert!(seed_present(&f, &instance));
    assert_eq!(
        lock(&f.manager.settle).get(instance.uuid),
        crate::state::SeedSettle::Untracked
    );

    // No domain: the row is not "stopped" either.
    f.fake.remove("web").await.unwrap();
    f.manager.poll_once().await.unwrap();
    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Provisioning
    );
}
