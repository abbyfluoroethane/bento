use super::*;
use crate::error::Refusal;
use crate::types::{Access, Arch, Checksum, HostId, ImageSource, State, Vm};

/// An empty database in a directory that lives as long as the test.
pub fn store() -> Store {
    let directory = tempfile::tempdir().unwrap().keep();
    Store::open(&directory.join("bento.db")).unwrap()
}

fn range() -> Prefix {
    "10.100.0.0/16".parse().unwrap()
}

const POLICY: Policy = Policy { overcommit_ratio: 1.0, name_cooldown: Duration::from_secs(3600) };

/// A deployment with an image on each machine. Each machine is `(name, GiB of
/// memory)`, and the first is the controller.
struct Fleet {
    store: Store,
    hosts: Vec<HostId>,
    ada: User,
}

fn fleet(machines: &[(&str, u64)]) -> Fleet {
    let store = store();
    let source = ImageSource { arch: Arch::X86_64, url: "https://e.org/i".into(), pinned: None };
    store.sync_images([("debian", vec![source])].into_iter()).unwrap();
    let local = store.ensure_local_host("m0", machines[0].0, "").unwrap();
    let runners: Vec<_> = machines[1..]
        .iter()
        .enumerate()
        .map(|(i, (name, _))| {
            let address = std::net::Ipv4Addr::new(192, 168, 1, 10 + i as u8);
            ((*name).to_owned(), format!("http://{address}:1"), address)
        })
        .collect();
    store.sync_runners(local, Some([192, 168, 1, 1].into()), &runners).unwrap();
    if machines.len() > 1 {
        store.split_slots(26).unwrap();
        for (i, (name, _)) in machines.iter().enumerate().skip(1) {
            store.give_slot(i as u32, name).unwrap();
        }
    }
    let ids: Vec<HostId> = store.hosts().unwrap().iter().map(|host| host.id).collect();
    for (i, (id, (_, gib))) in ids.iter().zip(machines).enumerate() {
        let report = HostReport {
            machine_id: format!("m{i}"),
            arch: Arch::X86_64,
            cpu_count: 8,
            memory_mib: gib * 1024,
            storage_gib: 500,
            storage_free_gib: 400,
        };
        store.record_report(*id, &report).unwrap();
        store.record_image(*id, "debian", Arch::X86_64, &checksum("a"), 1, 3 << 30).unwrap();
    }
    let ada = store.register_user("ada", "ada@e.org", "sub-ada", range()).unwrap();
    Fleet { store, hosts: ids, ada }
}

fn checksum(digit: &str) -> Checksum {
    digit.repeat(64).parse().unwrap()
}

impl Fleet {
    fn place(&self, name: &str, gib: u64) -> Result<Vm> {
        self.place_for(&self.ada, name, gib, None)
    }

    fn place_for(&self, owner: &User, name: &str, gib: u64, copy_of: Option<&Vm>) -> Result<Vm> {
        let new = NewVm {
            name,
            owner,
            image: "debian",
            arch: None,
            vcpu: 1,
            memory_mib: gib * 1024,
            disk_gib: 20,
            nested: false,
            ksm: true,
            copy_of,
        };
        self.store.place(&new, POLICY)
    }

    fn user(&self, name: &str) -> User {
        self.store.register_user(name, "", &format!("sub-{name}"), range()).unwrap()
    }
}

fn status(error: anyhow::Error) -> (u16, String) {
    let refusal = error.downcast_ref::<Refusal>().unwrap_or_else(|| panic!("{error:#}"));
    (refusal.status, refusal.message.clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn new_vms_go_to_the_emptiest_machine() {
    let fleet = fleet(&[("big", 32), ("small", 8)]);
    let placed: Vec<String> =
        (0..5).map(|i| fleet.place(&format!("vm{i}"), 4).unwrap().node).collect();
    // The fourth would fill either to a half. The small one has fewer vCPUs
    // promised.
    assert_eq!(placed, ["big", "big", "big", "small", "big"].map(str::to_owned));
}

#[tokio::test(flavor = "multi_thread")]
async fn each_machine_gives_addresses_from_its_own_slots() {
    let fleet = fleet(&[("one", 8), ("two", 8)]);
    let first = fleet.place("a", 2).unwrap();
    let second = fleet.place("b", 2).unwrap();
    assert_eq!((&*first.node, first.address.to_string()), ("one", "10.100.0.2".into()));
    assert_eq!((&*second.node, second.address.to_string()), ("two", "10.100.0.65".into()));
    // Another user has another /24, on the same machines.
    let bob = fleet.user("bob");
    let third = fleet.place_for(&bob, "c", 2, None).unwrap();
    assert_eq!(third.address.octets()[2], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_fleet_refuses_with_every_reason() {
    let fleet = fleet(&[("one", 4), ("two", 4)]);
    fleet.store.record_unreachable(fleet.hosts[1], "connection refused").unwrap();
    fleet.place("a", 3).unwrap();
    let (code, message) = status(fleet.place("b", 3).unwrap_err());
    assert_eq!(code, 409);
    assert!(
        message.contains("one has 1024 MiB of memory left of 4096, the VM wants 3072"),
        "{message}"
    );
    assert!(message.contains("two is not ready: connection refused"), "{message}");
    // The refusal left nothing behind.
    assert_eq!(fleet.store.vms().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draining_machine_or_one_with_a_broken_network_gets_nothing() {
    let fleet = fleet(&[("one", 8), ("two", 64)]);
    fleet.store.set_active("two", false).unwrap();
    assert_eq!(fleet.place("a", 1).unwrap().node, "one");
    fleet.store.set_active("two", true).unwrap();
    fleet.store.record_network(fleet.hosts[1], Some("network: nft failed")).unwrap();
    assert_eq!(fleet.place("b", 1).unwrap().node, "one");
    fleet.store.record_network(fleet.hosts[1], None).unwrap();
    assert_eq!(fleet.place("c", 1).unwrap().node, "two");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_stays_with_its_source_and_its_base() {
    let fleet = fleet(&[("one", 8), ("two", 64)]);
    let source = fleet.place("a", 1).unwrap();
    assert_eq!(source.node, "two");
    let newer = fleet.hosts[1];
    fleet.store.record_image(newer, "debian", Arch::X86_64, &checksum("b"), 1, 3 << 30).unwrap();
    let copy = fleet.place_for(&fleet.ada, "b", 1, Some(&source)).unwrap();
    assert_eq!((copy.node, copy.base_checksum), ("two".into(), checksum("a")));
    assert_eq!(fleet.place("c", 1).unwrap().base_checksum, checksum("b"));
    // The old version stays while a VM needs it, and then it goes.
    fleet.store.forget_images(newer).unwrap();
    assert!(fleet.store.image_bases(newer).unwrap().contains(&checksum("a")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_released_name_waits_for_its_last_owner() {
    let fleet = fleet(&[("one", 32)]);
    let bob = fleet.user("bob");
    let vm = fleet.place("web", 1).unwrap();
    assert_eq!(status(fleet.place_for(&bob, "web", 1, None).unwrap_err()).1, "that name is taken");
    fleet.store.delete_vm(&vm).unwrap();
    let error = fleet.place_for(&bob, "web", 1, None).unwrap_err();
    let refusal = error.downcast_ref::<Refusal>().unwrap();
    assert!(refusal.cooldown_seconds.is_some_and(|seconds| (3500..=3600).contains(&seconds)));
    let vm = fleet.place("web", 1).unwrap();
    // A rename releases the old name in the same way.
    fleet.store.rename_vm(&vm, "site", POLICY.name_cooldown).unwrap();
    assert!(fleet.place_for(&bob, "web", 1, None).is_err());
    assert!(fleet.place_for(&bob, "site", 1, None).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn access_is_the_best_of_what_was_granted() {
    let fleet = fleet(&[("one", 32)]);
    let (bob, eve) = (fleet.user("bob"), fleet.user("eve"));
    let vm = fleet.place("web", 1).unwrap();
    let may = |user: &User, need| fleet.store.authorize(user.id, vm.uuid, need).map(|(_, got)| got);
    assert_eq!(may(&fleet.ada, Access::Owner).unwrap(), Access::Owner);
    // A VM someone cannot see answers like one that does not exist.
    assert_eq!(status(may(&bob, Access::Connect).unwrap_err()).0, 404);

    fleet.store.share_with_everyone(vm.uuid, Some(Access::Visit)).unwrap();
    assert_eq!(fleet.store.access(eve.id, &vm).unwrap(), Some(Access::Visit));
    assert_eq!(status(may(&eve, Access::Connect).unwrap_err()).0, 404);
    assert!(fleet.store.visible_vms(eve.id).unwrap().is_empty());

    fleet.store.share(vm.uuid, bob.id, Access::Connect).unwrap();
    assert_eq!(status(may(&bob, Access::Manage).unwrap_err()).0, 403);
    fleet.store.share(vm.uuid, bob.id, Access::Manage).unwrap();
    assert_eq!(may(&bob, Access::Manage).unwrap(), Access::Manage);
    assert_eq!(status(may(&bob, Access::Owner).unwrap_err()).0, 403);
    assert_eq!(fleet.store.visible_vms(bob.id).unwrap().len(), 1);

    fleet.store.unshare(vm.uuid, bob.id).unwrap();
    assert!(may(&bob, Access::Connect).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resize_needs_room_and_shrinking_never_does() {
    let fleet = fleet(&[("one", 8)]);
    let vm = fleet.place("a", 4).unwrap();
    fleet.place("b", 4).unwrap();
    let bigger = Vm { memory_mib: 5 * 1024, ..vm.clone() };
    assert_eq!(status(fleet.store.resize_vm(&bigger, 1.0).unwrap_err()).0, 409);
    fleet.store.resize_vm(&bigger, 2.0).unwrap();
    let smaller = Vm { memory_mib: 4608, ..vm.clone() };
    fleet.store.resize_vm(&smaller, 1.0).unwrap();
    assert_eq!(fleet.store.vm(vm.uuid).unwrap().memory_mib, 4608);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_observation_never_overwrites_a_newer_action() {
    let fleet = fleet(&[("one", 8)]);
    let vm = fleet.place("a", 1).unwrap();
    fleet.store.set_state(vm.uuid, State::Running).unwrap();
    // The poll read the row while the VM was provisioning.
    fleet.store.observe_state(&vm, State::Stopped).unwrap();
    let now = fleet.store.vm(vm.uuid).unwrap();
    assert_eq!(now.state, State::Running);
    fleet.store.observe_state(&now, State::Stopped).unwrap();
    assert_eq!(fleet.store.vm(vm.uuid).unwrap().state, State::Stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn slots_split_in_place_and_move_only_when_empty() {
    let fleet = fleet(&[("one", 8), ("two", 8)]);
    let vm = fleet.place("a", 2).unwrap();
    assert!(fleet.store.give_slot(0, "two").is_err());
    fleet.store.split_slots(27).unwrap();
    let slots = fleet.store.slots().unwrap();
    // Slot 0 became 0 and 1, slot 1 became 2 and 3.
    let owned: Vec<_> = slots[..4].iter().map(|slot| (slot.0, slot.1 == vm.host_id)).collect();
    assert_eq!(owned, [(0, true), (1, true), (2, false), (3, false)]);
    assert_eq!(slots[0].2, 1);
    fleet.store.give_slot(1, "two").unwrap();
    assert!(fleet.store.split_slots(26).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_network_names_the_others() {
    let fleet = fleet(&[("one", 8), ("two", 8)]);
    let (one, two) = (fleet.hosts[0], fleet.hosts[1]);
    let vm = fleet.place("a", 2).unwrap();
    fleet.store.set_visibility(vm.uuid, crate::types::Visibility::Public).unwrap();
    // The second runner listens on an address that is not its underlay.
    let config = crate::config::Config::parse(
        "base_domain = 'b.example'\nvm_private_access = ['172.20.0.0/24']\n\
         dns = ['10.0.0.53', 'fd00::53']\n[[runners]]\nname = 'two'\n\
         endpoint = 'http://192.168.60.11:1'\nunderlay = '192.168.1.11'",
    )
    .unwrap();
    let network = |host| fleet.store.machine_network(host, one, &config).unwrap();
    let (here, there) = (network(one), network(two));
    assert_eq!(here.remote_slots, [(1, [192, 168, 1, 10].into())]);
    assert_eq!(here.published, [(vm.address, 80)]);
    assert!(here.frontends.is_empty() && there.published.is_empty());
    assert_eq!(there.frontends, [std::net::Ipv4Addr::new(192, 168, 1, 1)]);
    assert_eq!(there.management.len(), 3);
    assert!(there.management.contains(&[192, 168, 60, 11].into()));
    // What the operator opened goes to every machine; a runner has no such key.
    assert_eq!(there.vm_private_access, config.vm_private_access);
    assert_eq!(there.resolvers, [std::net::Ipv4Addr::new(10, 0, 0, 53)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_known_machine_keeps_its_row_when_its_entry_changes() {
    let fleet = fleet(&[("one", 8), ("two", 8)]);
    let two = fleet.store.host(fleet.hosts[1]).unwrap();
    let moved =
        [("renamed".to_owned(), "http://192.168.1.99:1".to_owned(), [192, 168, 1, 99].into())];
    fleet.store.sync_runners(fleet.hosts[0], None, &moved).unwrap();
    let hosts = fleet.store.hosts().unwrap();
    assert_eq!(hosts.len(), 3);
    assert_eq!(hosts[1].endpoint, None);
    let report = HostReport {
        machine_id: two.machine_id.unwrap(),
        arch: Arch::X86_64,
        cpu_count: 8,
        memory_mib: 1,
        storage_gib: 1,
        storage_free_gib: 1,
    };
    assert_eq!(fleet.store.record_report(hosts[2].id, &report).unwrap(), two.id);
    let hosts = fleet.store.hosts().unwrap();
    assert_eq!((hosts.len(), hosts[1].endpoint.as_deref()), (2, Some("http://192.168.1.99:1")));
}

#[tokio::test(flavor = "multi_thread")]
async fn one_controller_at_a_time_and_a_later_one_outranks_it() {
    let store = store();
    let ttl = Duration::from_secs(30);
    let first = store.acquire_lease("a", ttl).unwrap().unwrap();
    assert!(store.acquire_lease("b", ttl).unwrap().is_err());
    assert!(store.renew_lease("a", ttl).unwrap() && !store.renew_lease("b", ttl).unwrap());
    store.release_lease("a").unwrap();
    assert!(store.acquire_lease("b", ttl).unwrap().unwrap() > first);
    // Also on a database from before, where the counter is lower.
    assert!(self::store().acquire_lease("c", ttl).unwrap().unwrap() >= first);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_works_once_and_a_key_has_one_owner() {
    let store = store();
    let user = store.register_user("ada", "", "s", range()).unwrap();
    let soon = Time::now().after(Duration::from_secs(60));
    store.create_pairing("hash", "ssh-ed25519 A", "SHA256:x", "", soon).unwrap();
    let pairing = store.pairing("hash").unwrap().unwrap();
    store.link(&pairing, user.id).unwrap();
    assert_eq!(store.paired_user(pairing.id).unwrap().unwrap().name, "ada");
    assert_eq!(store.user_with_key("SHA256:x").unwrap().unwrap().id, user.id);
    assert_eq!(status(store.link(&pairing, user.id).unwrap_err()).0, 410);
    assert_eq!(status(store.add_ssh_key(user.id, "k", "SHA256:x", "").unwrap_err()).0, 409);
}

#[tokio::test(flavor = "multi_thread")]
async fn user_names_and_subnets_do_not_collide() {
    let store = store();
    let names: Vec<_> = (0..3)
        .map(|i| store.register_user("ada", "", &i.to_string(), range()).unwrap())
        .map(|user| (user.name, user.subnet.to_string()))
        .collect();
    let expected =
        [("ada", "10.100.0.0/24"), ("ada-2", "10.100.1.0/24"), ("ada-3", "10.100.2.0/24")];
    assert_eq!(names, expected.map(|(name, subnet)| (name.to_owned(), subnet.to_owned())));
}

/// A deployment that stopped at the schema before the last 0.9 changes.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_database_is_upgraded_and_a_newer_one_refused() {
    let path = tempfile::tempdir().unwrap().keep().join("bento.db");
    drop(Store::open(&path).unwrap());
    let edit = |sql: &str| Connection::open(&path).unwrap().execute_batch(sql).unwrap();
    edit(
        "ALTER TABLE instances DROP COLUMN hardware; DROP TABLE oauth_records; \
          UPDATE schema_migrations SET version = 14",
    );
    let store = Store::open(&path).unwrap();
    assert!(store.vms().unwrap().is_empty());
    store.sweep_oauth().unwrap();
    edit("UPDATE schema_migrations SET version = 99 WHERE version = 16");
    assert!(Store::open(&path).is_err());
    edit("DELETE FROM schema_migrations; INSERT INTO schema_migrations VALUES (9, '', '')");
    let error = format!("{:#}", Store::open(&path).err().unwrap());
    assert!(error.contains("0.9"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dump_is_a_whole_database() {
    let store = store();
    store.register_user("ada", "", "s", range()).unwrap();
    let copy = tempfile::tempdir().unwrap().keep().join("copy.db");
    store.dump(&copy).unwrap();
    assert!(store.dump(&copy).is_err());
    assert_eq!(Store::open(&copy).unwrap().users().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn visible_vms_and_usage_are_single_queries_with_the_best_access() {
    let fleet = fleet(&[("one", 32)]);
    let bob = fleet.user("bob");
    let both = fleet.place_for(&bob, "a", 1, None).unwrap();
    let visit = fleet.place_for(&bob, "b", 1, None).unwrap();
    let hidden = fleet.place_for(&bob, "c", 1, None).unwrap();
    let own = fleet.place("d", 2).unwrap();
    fleet.store.share(both.uuid, fleet.ada.id, Access::Manage).unwrap();
    fleet.store.share_with_everyone(both.uuid, Some(Access::Connect)).unwrap();
    fleet.store.share(visit.uuid, fleet.ada.id, Access::Visit).unwrap();
    // Her own VM, shared with everyone, is still hers.
    fleet.store.share_with_everyone(own.uuid, Some(Access::Connect)).unwrap();

    let seen: Vec<_> = fleet
        .store
        .visible_vms(fleet.ada.id)
        .unwrap()
        .into_iter()
        .map(|(vm, access)| (vm.name, vm.owner, vm.node, access))
        .collect();
    let row = |name: &str, owner: &str, access: Access| {
        (name.to_owned(), owner.to_owned(), "one".to_owned(), access)
    };
    assert_eq!(seen, [row("a", "bob", Access::Manage), row("d", "ada", Access::Owner)]);
    let named = |name| {
        let vm = fleet.store.visible_vm_named(fleet.ada.id, name).unwrap();
        vm.map(|(vm, access)| (vm.uuid, access))
    };
    assert_eq!(named("a"), Some((both.uuid, Access::Manage)));
    assert_eq!(named("d"), Some((own.uuid, Access::Owner)));
    assert_eq!((named("b"), named(&hidden.name), named("none")), (None, None, None));

    let usage = |user: &User| {
        let usage = fleet.store.owned_usage(user.id).unwrap();
        (usage.instances, usage.vcpu, usage.memory_mib, usage.disk_gib)
    };
    assert_eq!(usage(&fleet.ada), (1, 1, 2048, 20));
    assert_eq!(usage(&bob), (3, 3, 3072, 60));
    assert_eq!(usage(&fleet.user("eve")), (0, 0, 0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_change_the_version_and_reads_do_not() {
    let store = store();
    let mut last = store.version();
    let mut changed = || {
        let now = store.version();
        std::mem::replace(&mut last, now) != now
    };
    // Not the fallback: the index of the log is mapped.
    let stamp = || store.shm.as_ref().unwrap().stamp().unwrap();
    store.users().unwrap();
    assert!(!changed());
    store.register_user("ada", "", "s", range()).unwrap();
    assert!(changed() && !changed());
    // Another process writes: the generation stays, and only SQLite can tell.
    let (generation, before) = (store.generation.load(Ordering::Acquire), stamp());
    let other = Connection::open(store.path.as_deref().unwrap()).unwrap();
    other.execute("UPDATE users SET email = 'a@e.org'", []).unwrap();
    assert!(changed() && !changed());
    assert_ne!(stamp(), before);
    assert_eq!(store.generation.load(Ordering::Acquire), generation);
    // A checkpoint restarts the log, and the writes after it still show.
    other.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).unwrap();
    changed();
    for email in ["b@e.org", "c@e.org"] {
        other.execute("UPDATE users SET email = ?", [email]).unwrap();
        assert!(changed() && !changed());
    }
    // Closing the other connection leaves the mapping and the locks in place.
    drop(other);
    assert!(!changed());
    store.register_user("bob", "", "t", range()).unwrap();
    assert!(changed());
    assert_eq!(store.users().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_changes_nothing_writes_nothing() {
    let fleet = fleet(&[("one", 8)]);
    let vm = fleet.place("a", 1).unwrap();
    let before = fleet.store.version();
    fleet.store.observe_state(&vm, vm.state).unwrap();
    let host = fleet.hosts[0];
    fleet.store.record_image(host, "debian", Arch::X86_64, &checksum("a"), 1, 3 << 30).unwrap();
    assert_eq!(fleet.store.version(), before);
    // Another version becomes current, and then the first one again.
    for digit in ["b", "a"] {
        let new = checksum(digit);
        fleet.store.record_image(host, "debian", Arch::X86_64, &new, 1, 3 << 30).unwrap();
        assert_eq!(fleet.store.wanted_images(host, Arch::X86_64).unwrap()[0].2, Some(new));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn image_status_groups_holders_and_old_bases_by_image_and_arch() {
    let fleet = fleet(&[("two", 8), ("one", 64)]);
    let source = |arch| ImageSource { arch, url: "https://e.org/i".into(), pinned: None };
    let both = || vec![source(Arch::X86_64), source(Arch::Aarch64)];
    fleet.store.sync_images([("debian", both()), ("old", both())].into_iter()).unwrap();
    fleet.store.sync_images([("debian", both()), ("arch", vec![])].into_iter()).unwrap();
    // The VM goes to "one", which then moves to a newer version.
    let vm = fleet.place("a", 1).unwrap();
    assert_eq!(vm.node, "one");
    let newer = checksum("b");
    fleet.store.record_image(vm.host_id, "debian", Arch::X86_64, &newer, 1, 3 << 30).unwrap();

    let status: Vec<_> = fleet
        .store
        .image_status()
        .unwrap()
        .into_iter()
        .map(|image| {
            let arches: Vec<_> = image
                .arches
                .into_iter()
                .map(|arch| {
                    let holders: Vec<_> =
                        arch.holders.into_iter().map(|h| (h.host, h.checksum)).collect();
                    (arch.source.arch, holders, arch.older_instances)
                })
                .collect();
            (image.name, image.retired, arches)
        })
        .collect();
    let holders = vec![("one".to_owned(), newer), ("two".to_owned(), checksum("a"))];
    let debian = vec![(Arch::Aarch64, vec![], 0), (Arch::X86_64, holders, 1)];
    assert_eq!(
        status,
        [
            ("arch".to_owned(), true, vec![]),
            ("debian".to_owned(), false, debian),
            ("old".to_owned(), true, vec![]),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resize_can_be_taken_back_on_a_machine_that_shrank() {
    let fleet = fleet(&[("one", 8)]);
    let old = fleet.place("a", 4).unwrap();
    let report = HostReport {
        machine_id: "m0".into(),
        arch: Arch::X86_64,
        cpu_count: 8,
        memory_mib: 8 * 1024,
        storage_gib: 10,
        storage_free_gib: 0,
    };
    fleet.store.record_report(fleet.hosts[0], &report).unwrap();
    fleet.store.resize_vm(&Vm { memory_mib: 1024, ..old.clone() }, 1.0).unwrap();
    fleet.store.resize_vm(&old, f64::INFINITY).unwrap();
    assert_eq!(fleet.store.vm(old.uuid).unwrap().memory_mib, 4096);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_oauth_transaction_takes_effect_whole_or_not_at_all() {
    let store = store();
    let record = OauthRecord { key: "k".into(), body: "{}".into(), ..OauthRecord::default() };
    store.put_oauth("code", &record).unwrap();
    let failed: Result<()> = store.tx_oauth(|tx| {
        assert!(tx.take_oauth("code", "k")?.is_some());
        tx.put_oauth("used-code", &record)?;
        Err(refuse(500, "no"))
    });
    assert!(failed.is_err());
    assert!(store.oauth("code", "k").unwrap().is_some());
    assert!(store.oauth("used-code", "k").unwrap().is_none());
    assert!(store.tx_oauth(|tx| tx.take_oauth("code", "k")).unwrap().is_some());
    assert!(store.tx_oauth(|tx| tx.take_oauth("code", "k")).unwrap().is_none());
}

#[test]
fn a_database_in_memory_reads_what_it_wrote() {
    let store = Store::open_in_memory().unwrap();
    let before = store.version();
    store.register_user("ada", "", "s", range()).unwrap();
    assert_ne!(store.version(), before);
    assert_eq!(store.users().unwrap().len(), 1);
    let copy = tempfile::tempdir().unwrap().keep().join("copy.db");
    store.dump(&copy).unwrap();
    assert_eq!(Store::open(&copy).unwrap().users().unwrap().len(), 1);
}

/// Restoring renames the database file, so all of it must be there.
#[tokio::test]
async fn closing_folds_the_log_into_the_database_and_a_copy_is_whole() {
    let store = store();
    let path = store.path.clone().unwrap();
    store.register_user("ada", "", "s", range()).unwrap();
    store.users().unwrap();
    let copy = path.with_extension("copy");
    store.dump(&copy).unwrap();
    drop(store);
    assert!(!path.with_extension("db-wal").exists());
    assert_eq!(Store::open(&copy).unwrap().users().unwrap().len(), 1);
}
