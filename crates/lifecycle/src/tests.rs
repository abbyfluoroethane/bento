use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bento_cloudinit::Seed;
use bento_hypervisor::{
    AutostartClearer, Definer, DomainInfo, Error as HypervisorError, Fake, FakeDomain, Hypervisor,
    StopResult,
};
use bento_network::Plan;
use std::net::Ipv4Addr;

use bento_types::{
    Arch, Capacity, Checksum, Deployment, DesiredState, Image, ImageSource, ImageVersion, Instance,
    InstanceId, Placing, Slot, SlotState, State, User, UserId,
};
use tempfile::TempDir;
use time::macros::datetime;

use super::*;
use crate::poller::FIRST_BOOT_SETTLE;

fn boxed(message: &str) -> DynError {
    Box::new(io::Error::other(message.to_string()))
}

struct StoreData {
    /// The deployment slot division and who owns each slot
    /// (MULTI-NODE 7.1 and 7.2). The default matches a single-machine
    /// deployment: one `/24`-wide slot owned by host 1.
    runner_prefix: u8,
    slots: Vec<Slot>,
    /// How many machines could take an instance. One keeps the
    /// single-machine behaviour, where placement is not consulted.
    placeable_hosts: usize,
    /// What `choose_host` answers. `None` makes it refuse.
    chosen_host: Option<HostId>,
    /// The ceiling of one machine, when a test sets one.
    capacities: HashMap<HostId, Capacity>,
    instances: Vec<Instance>,
    users: HashMap<UserId, User>,
    images: HashMap<String, Image>,
    /// The version each machine holds as current, by machine and image.
    held: HashMap<(HostId, String), ImageVersion>,
    mutations: Vec<String>,
    released: Vec<String>,
    create_error: Option<String>,
    resize_error: Option<String>,
    rename_error: Option<String>,
    /// The capacity the manager handed to the last create or resize. The
    /// store is the layer that enforces it, so the manager's whole job
    /// here is to pass its configured value through unchanged.
    seen_capacity: Option<Capacity>,
}

impl Default for StoreData {
    fn default() -> Self {
        Self {
            runner_prefix: 24,
            placeable_hosts: 1,
            chosen_host: None,
            capacities: HashMap::new(),
            slots: vec![Slot {
                slot: 0,
                state: SlotState::Active,
                owner_host_id: HostId(1),
                ownership_epoch: 0,
                source_host_id: None,
                destination_host_id: None,
                operation_id: None,
            }],
            instances: Vec::new(),
            users: HashMap::new(),
            images: HashMap::new(),
            held: HashMap::new(),
            mutations: Vec::new(),
            released: Vec::new(),
            create_error: None,
            resize_error: None,
            rename_error: None,
            seen_capacity: None,
        }
    }
}

#[derive(Default)]
struct TestStore(Mutex<StoreData>);

impl TestStore {
    fn data(&self) -> std::sync::MutexGuard<'_, StoreData> {
        self.0.lock().unwrap()
    }
    fn add_user(&self, id: UserId, name: &str, subnet: &str) -> User {
        let user = User {
            id,
            name: name.into(),
            email: format!("{name}@example.test"),
            oidc_subject: None,
            subnet: subnet.parse().unwrap(),
            created_at: datetime!(2026-08-10 12:00 UTC),
        };
        self.data().users.insert(id, user.clone());
        user
    }
    /// Allows debian-13 for both architectures. With a byte, machines 1 and
    /// 2 both hold the x86_64 version filled with it.
    fn add_image(&self, byte: Option<u8>) {
        let mut data = self.data();
        data.images.insert(
            "debian-13".into(),
            Image {
                name: "debian-13".into(),
                sources: [Arch::X86_64, Arch::Aarch64]
                    .map(|arch| ImageSource {
                        arch,
                        url: format!("https://example.test/debian-{arch}"),
                        pinned: None,
                    })
                    .into(),
            },
        );
        if let Some(byte) = byte {
            for host in [HostId(1), HostId(2)] {
                data.held
                    .insert((host, "debian-13".into()), version(byte, Arch::X86_64));
            }
        }
    }
    /// A machine holds a different version.
    fn hold(&self, host: HostId, byte: u8, arch: Arch) {
        self.data()
            .held
            .insert((host, "debian-13".into()), version(byte, arch));
    }
}

fn version(byte: u8, arch: Arch) -> ImageVersion {
    ImageVersion {
        checksum: Checksum::filled(byte),
        image_name: "debian-13".into(),
        arch,
        size: 1,
        virtual_size: Some(2 << 30),
        fetched_at: datetime!(2026-08-10 12:00 UTC),
    }
}

#[async_trait]
impl Store for TestStore {
    async fn create_instance(
        &self,
        instance: Instance,
        _: Duration,
        capacity: Capacity,
    ) -> std::result::Result<(), DynError> {
        let mut data = self.data();
        data.seen_capacity = Some(capacity);
        data.mutations.push(format!("create {}", instance.name));
        if let Some(error) = &data.create_error {
            return Err(boxed(error));
        }
        data.instances.push(instance);
        Ok(())
    }
    async fn delete_instance(&self, uuid: InstanceId) -> std::result::Result<Instance, DynError> {
        let mut data = self.data();
        data.mutations.push(format!("delete {uuid}"));
        let index = data
            .instances
            .iter()
            .position(|item| item.uuid == uuid)
            .ok_or_else(|| boxed("not found"))?;
        let instance = data.instances.remove(index);
        data.released.push(instance.name.clone());
        Ok(instance)
    }
    async fn instance(&self, uuid: InstanceId) -> std::result::Result<Instance, DynError> {
        self.data()
            .instances
            .iter()
            .find(|item| item.uuid == uuid)
            .cloned()
            .ok_or_else(|| boxed("not found"))
    }
    async fn instances(&self) -> std::result::Result<Vec<Instance>, DynError> {
        Ok(self.data().instances.clone())
    }
    async fn instances_on_host(
        &self,
        host_id: HostId,
    ) -> std::result::Result<Vec<Instance>, DynError> {
        Ok(self
            .data()
            .instances
            .iter()
            .filter(|item| item.host_id == host_id)
            .cloned()
            .collect())
    }
    async fn instances_to_restore(
        &self,
        host_id: HostId,
    ) -> std::result::Result<Vec<Instance>, DynError> {
        Ok(self
            .data()
            .instances
            .iter()
            .filter(|item| {
                item.host_id == host_id
                    && item.desired_state == DesiredState::Running
                    && item.state == State::Stopped
            })
            .cloned()
            .collect())
    }
    async fn finish_provisioning(
        &self,
        uuid: InstanceId,
        observed: State,
    ) -> std::result::Result<bool, DynError> {
        let mut data = self.data();
        data.mutations
            .push(format!("finish-provisioning {uuid} {observed}"));
        match data
            .instances
            .iter_mut()
            .find(|item| item.uuid == uuid && item.state == State::Provisioning)
        {
            Some(item) => {
                item.state = observed;
                Ok(true)
            }
            None => Ok(false),
        }
    }
    async fn provisioning_instances(
        &self,
        host_id: HostId,
    ) -> std::result::Result<Vec<Instance>, DynError> {
        Ok(self
            .data()
            .instances
            .iter()
            .filter(|item| item.host_id == host_id && item.state == State::Provisioning)
            .cloned()
            .collect())
    }
    async fn image(&self, name: &str) -> std::result::Result<Image, DynError> {
        self.data()
            .images
            .get(name)
            .cloned()
            .ok_or_else(|| boxed(&format!("no image {name}")))
    }
    async fn host_current_version(
        &self,
        host_id: HostId,
        image_name: &str,
    ) -> std::result::Result<Option<ImageVersion>, DynError> {
        Ok(self
            .data()
            .held
            .get(&(host_id, image_name.to_owned()))
            .cloned())
    }
    async fn host_capacity(&self, host_id: HostId) -> std::result::Result<Capacity, DynError> {
        // Every machine has the same generous ceiling unless a test says
        // otherwise, so only a test about capacity sees one.
        Ok(self
            .data()
            .capacities
            .get(&host_id)
            .copied()
            .unwrap_or(TEST_CAPACITY))
    }

    async fn choose_host(&self, want: Placing) -> std::result::Result<Placed, DynError> {
        let data = self.data();
        let host_id = data
            .chosen_host
            .ok_or_else(|| boxed("no machine can take this instance"))?;
        let version = data
            .held
            .get(&(host_id, want.image_name))
            .cloned()
            .ok_or_else(|| boxed("the chosen machine holds no version"))?;
        Ok(Placed { host_id, version })
    }

    async fn placeable_hosts(&self) -> std::result::Result<usize, DynError> {
        Ok(self.data().placeable_hosts)
    }

    async fn deployment(&self) -> std::result::Result<Deployment, DynError> {
        Ok(Deployment {
            runner_prefix: self.data().runner_prefix,
        })
    }

    async fn slots(&self) -> std::result::Result<Vec<Slot>, DynError> {
        Ok(self.data().slots.clone())
    }

    async fn user_by_id(&self, id: UserId) -> std::result::Result<User, DynError> {
        self.data()
            .users
            .get(&id)
            .cloned()
            .ok_or_else(|| boxed("no user"))
    }
    async fn rename_instance(
        &self,
        uuid: InstanceId,
        name: &str,
        _: Duration,
    ) -> std::result::Result<(), DynError> {
        let mut data = self.data();
        data.mutations.push(format!("rename {uuid} {name}"));
        if let Some(error) = &data.rename_error {
            return Err(boxed(error));
        }
        let item = data
            .instances
            .iter_mut()
            .find(|item| item.uuid == uuid)
            .ok_or_else(|| boxed("not found"))?;
        let old = std::mem::replace(&mut item.name, name.into());
        data.released.push(old);
        Ok(())
    }
    async fn check_resize(
        &self,
        uuid: InstanceId,
        _memory: u64,
        _disk: u64,
        _capacity: Capacity,
    ) -> std::result::Result<(), DynError> {
        let data = self.data();
        if let Some(error) = &data.resize_error {
            return Err(boxed(error));
        }
        data.instances
            .iter()
            .find(|item| item.uuid == uuid)
            .map(|_| ())
            .ok_or_else(|| boxed("not found"))
    }
    async fn resize(
        &self,
        uuid: InstanceId,
        vcpu: u32,
        memory: u64,
        disk: u64,
        nested: bool,
        capacity: Capacity,
    ) -> std::result::Result<(), DynError> {
        let mut data = self.data();
        data.seen_capacity = Some(capacity);
        data.mutations.push(format!("resize {uuid}"));
        if let Some(error) = &data.resize_error {
            return Err(boxed(error));
        }
        let item = data
            .instances
            .iter_mut()
            .find(|item| item.uuid == uuid)
            .ok_or_else(|| boxed("not found"))?;
        item.vcpu = vcpu;
        item.memory_mib = memory;
        item.disk_gib = disk;
        item.nested = nested;
        Ok(())
    }
    async fn set_desired_state(
        &self,
        uuid: InstanceId,
        state: DesiredState,
    ) -> std::result::Result<(), DynError> {
        let mut data = self.data();
        data.mutations.push(format!("desired {uuid} {state}"));
        data.instances
            .iter_mut()
            .find(|item| item.uuid == uuid)
            .ok_or_else(|| boxed("not found"))?
            .desired_state = state;
        Ok(())
    }
    async fn set_observed_state(
        &self,
        uuid: InstanceId,
        state: State,
    ) -> std::result::Result<(), DynError> {
        let mut data = self.data();
        data.mutations.push(format!("observed {uuid} {state}"));
        data.instances
            .iter_mut()
            .find(|item| item.uuid == uuid)
            .ok_or_else(|| boxed("not found"))?
            .state = state;
        Ok(())
    }
    async fn update_observed_states(
        &self,
        states: HashMap<InstanceId, State>,
    ) -> std::result::Result<(), DynError> {
        let mut data = self.data();
        data.mutations
            .push(format!("observed-batch {}", states.len()));
        for item in &mut data.instances {
            // Like the real store, the poll write leaves a row that a
            // create still owns alone (SPEC 11.2).
            if item.state != State::Provisioning
                && let Some(state) = states.get(&item.uuid)
            {
                item.state = *state;
            }
        }
        Ok(())
    }
}

/// Stands in for the machine that builds an instance.
///
/// It defines the domain in the same fake hypervisor the manager reads,
/// which is what a real machine does, and it records which machine was
/// asked so a placement test can assert where the work went.
struct TestImages {
    calls: Mutex<Vec<String>>,
    error: Mutex<Option<String>>,
    /// The `host_id` of every provision request, in order.
    placed_on: Mutex<Vec<HostId>>,
    /// The `host_id` of every hypervisor lookup, in order. An action on
    /// an instance asks for the machine that runs it.
    acted_on: Mutex<Vec<HostId>>,
    /// Machines that cannot be reached, by id.
    unreachable: Mutex<Vec<HostId>>,
    /// Every redefine request as `host name previous`, in order.
    redefined: Mutex<Vec<String>>,
    /// Every remote disk resize as `host uuid gib`, in order.
    disk_resized: Mutex<Vec<String>>,
    /// Makes a remote disk resize fail.
    disk_error: Mutex<Option<String>>,
    /// Makes `provision` create the domain and then report an error, as a
    /// runner does when its reply is lost (MULTI-NODE 14.1).
    lose_reply: Mutex<bool>,
    /// Makes `provision` announce itself and wait, so a test can run
    /// another action while a create is in flight.
    gate: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// The machine this fake stands for. Only work aimed here reaches
    /// the hypervisor, as with the real one.
    fake: Arc<Fake>,
    /// The seed image is written by the machine that builds the
    /// instance, so this fake writes it (SPEC 5.2).
    iso: Arc<TestIso>,
    storage_dir: PathBuf,
}

impl TestImages {
    fn new(fake: Arc<Fake>, iso: Arc<TestIso>, storage_dir: PathBuf) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            error: Mutex::new(None),
            placed_on: Mutex::new(Vec::new()),
            acted_on: Mutex::new(Vec::new()),
            unreachable: Mutex::new(Vec::new()),
            redefined: Mutex::new(Vec::new()),
            disk_resized: Mutex::new(Vec::new()),
            disk_error: Mutex::new(None),
            lose_reply: Mutex::new(false),
            gate: Mutex::new(None),
            fake,
            iso,
            storage_dir,
        }
    }
}

#[async_trait]
impl Fleet for TestImages {
    async fn provision(&self, spec: &ProvisionSpec) -> std::result::Result<State, DynError> {
        self.placed_on.lock().unwrap().push(spec.host_id);
        self.calls.lock().unwrap().push(format!(
            "{} {} {}",
            spec.instance.base_checksum, spec.instance.uuid, spec.instance.disk_gib
        ));
        let overlay = self
            .storage_dir
            .join(format!("{}.qcow2", spec.instance.uuid));
        let seed_iso = self
            .storage_dir
            .join(format!("{}-seed.iso", spec.instance.uuid));
        if let Some(error) = self.error.lock().unwrap().clone() {
            return Err(boxed(&error));
        }
        let gate = self.gate.lock().unwrap().clone();
        if let Some((entered, release)) = gate {
            entered.notify_one();
            release.notified().await;
        }
        tokio::fs::write(&overlay, b"overlay").await?;
        if let Err(error) = self.iso.build(&spec.seed, &seed_iso).await {
            self.unwind(spec.instance.uuid).await;
            return Err(error);
        }
        let xml = bento_hypervisor::domain_xml(&bento_hypervisor::DomainSpec {
            name: spec.instance.name.clone(),
            uuid: spec.instance.uuid,
            vcpu: spec.instance.vcpu,
            memory_mib: spec.instance.memory_mib,
            disk_path: self
                .storage_dir
                .join(format!("{}.qcow2", spec.instance.uuid))
                .display()
                .to_string(),
            iso_path: Some(
                self.storage_dir
                    .join(format!("{}-seed.iso", spec.instance.uuid))
                    .display()
                    .to_string(),
            ),
            network: spec.network.clone(),
            mac: spec.instance.mac,
            nested: spec.instance.nested,
            ksm: spec.instance.ksm,
            arch: spec.instance.arch,
        })
        .map_err(|error| boxed(&error.to_string()))?;
        if let Err(error) = bento_hypervisor::Hypervisor::create(self.fake.as_ref(), &xml).await {
            self.unwind(spec.instance.uuid).await;
            return Err(boxed(&error.to_string()));
        }
        if *self.lose_reply.lock().unwrap() {
            return Err(boxed("reply lost"));
        }
        Ok(if spec.start {
            State::Running
        } else {
            State::Stopped
        })
    }

    async fn deprovision(
        &self,
        _host_id: HostId,
        instance: &Instance,
    ) -> std::result::Result<(), DynError> {
        self.unwind(instance.uuid).await;
        Ok(())
    }

    async fn hypervisor(&self, host_id: HostId) -> Option<Arc<dyn bento_hypervisor::Hypervisor>> {
        self.acted_on.lock().unwrap().push(host_id);
        if self.unreachable.lock().unwrap().contains(&host_id) {
            return None;
        }
        // One fake machine stands for the whole fleet here, so an action
        // aimed anywhere reaches the same domains the manager reads. Its
        // `remove` deletes the files, as a runner's does (MULTI-NODE 11.5).
        Some(Arc::new(RunnerLike {
            fake: self.fake.clone(),
            storage_dir: self.storage_dir.clone(),
        }))
    }

    async fn resize_disk(
        &self,
        host_id: HostId,
        instance: &Instance,
        disk_gib: u64,
    ) -> std::result::Result<(), DynError> {
        self.disk_resized
            .lock()
            .unwrap()
            .push(format!("{host_id} {} {disk_gib}", instance.uuid));
        match self.disk_error.lock().unwrap().clone() {
            Some(error) => Err(boxed(&error)),
            None => Ok(()),
        }
    }

    async fn redefine(&self, spec: &RedefineSpec) -> std::result::Result<State, DynError> {
        let name = &spec.instance.name;
        self.redefined.lock().unwrap().push(format!(
            "{} {name} {}",
            spec.host_id,
            spec.previous_name.as_deref().unwrap_or("-")
        ));
        if let Some(error) = self.error.lock().unwrap().clone() {
            return Err(boxed(&error));
        }
        // What a runner does: undefine the old name, keep every file, and
        // define the new name stopped.
        if let Some(previous) = spec.previous_name.as_deref().filter(|p| *p != name)
            && let Some(mut domain) = self.fake.domain(previous)
        {
            if domain.state != State::Stopped {
                return Err(boxed(&format!("{previous} is {}", domain.state)));
            }
            bento_hypervisor::Hypervisor::remove(self.fake.as_ref(), previous).await?;
            domain.name.clone_from(name);
            domain.xml = format!("<name>{name}</name>");
            self.fake.set_domain(domain);
        }
        Ok(State::Stopped)
    }
}

/// The hypervisor of another machine, reached through its runner. It is
/// the shared fake, except that `remove` also deletes the overlay and the
/// seed image, because a runner's `RemoveInstance` does (MULTI-NODE 11.5).
/// A rename that undefines through it loses the disk, which is the bug
/// these tests guard against.
struct RunnerLike {
    fake: Arc<Fake>,
    storage_dir: PathBuf,
}

#[async_trait]
impl Hypervisor for RunnerLike {
    async fn create(&self, xml: &str) -> std::result::Result<(), HypervisorError> {
        self.fake.create(xml).await
    }
    async fn start(&self, name: &str) -> std::result::Result<(), HypervisorError> {
        self.fake.start(name).await
    }
    async fn stop(
        &self,
        name: &str,
    ) -> std::result::Result<bento_hypervisor::StopResult, HypervisorError> {
        self.fake.stop(name).await
    }
    async fn reboot(&self, name: &str) -> std::result::Result<(), HypervisorError> {
        self.fake.reboot(name).await
    }
    async fn remove(&self, name: &str) -> std::result::Result<(), HypervisorError> {
        let uuid = self.fake.domain(name).map(|domain| domain.uuid);
        self.fake.remove(name).await?;
        if let Some(uuid) = uuid {
            for file in [format!("{uuid}.qcow2"), format!("{uuid}-seed.iso")] {
                let _ = tokio::fs::remove_file(self.storage_dir.join(file)).await;
            }
        }
        Ok(())
    }
    async fn list(&self) -> std::result::Result<Vec<DomainInfo>, HypervisorError> {
        self.fake.list().await
    }
    async fn state(&self, name: &str) -> std::result::Result<State, HypervisorError> {
        self.fake.state(name).await
    }
}

/// A hypervisor that pauses the first `state` call after `arm`, once the
/// real answer is known. It holds an action between its check and its act,
/// so that a test can run another action in that gap.
struct GateHyp {
    fake: Arc<Fake>,
    armed: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl GateHyp {
    fn new(fake: Arc<Fake>) -> Arc<Self> {
        Arc::new(Self {
            fake,
            armed: std::sync::atomic::AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        })
    }
    fn arm(&self) {
        self.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// Lets the paused action go on after a real delay, long enough for a
    /// competing action to run if nothing stops it.
    async fn release_later(&self) {
        tokio::time::sleep(Duration::from_millis(40)).await;
        self.release.notify_one();
    }
}

#[async_trait]
impl Hypervisor for GateHyp {
    async fn create(&self, xml: &str) -> std::result::Result<(), HypervisorError> {
        self.fake.create(xml).await
    }
    async fn start(&self, name: &str) -> std::result::Result<(), HypervisorError> {
        self.fake.start(name).await
    }
    async fn stop(&self, name: &str) -> std::result::Result<StopResult, HypervisorError> {
        self.fake.stop(name).await
    }
    async fn reboot(&self, name: &str) -> std::result::Result<(), HypervisorError> {
        self.fake.reboot(name).await
    }
    async fn remove(&self, name: &str) -> std::result::Result<(), HypervisorError> {
        self.fake.remove(name).await
    }
    async fn list(&self) -> std::result::Result<Vec<DomainInfo>, HypervisorError> {
        self.fake.list().await
    }
    async fn state(&self, name: &str) -> std::result::Result<State, HypervisorError> {
        let answer = self.fake.state(name).await;
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        answer
    }
}

impl TestImages {
    /// A real machine removes its own partial work before it reports a
    /// failure, so this one does too.
    async fn unwind(&self, uuid: InstanceId) {
        let seed_iso = self.storage_dir.join(format!("{uuid}-seed.iso"));
        self.iso.seeds.lock().unwrap().remove(&seed_iso);
        let _ = tokio::fs::remove_file(&seed_iso).await;
        let _ = tokio::fs::remove_file(self.storage_dir.join(format!("{uuid}.qcow2"))).await;
    }
}

#[derive(Default)]
struct TestIso {
    seeds: Mutex<HashMap<PathBuf, Seed>>,
    error: Mutex<Option<String>>,
}
#[async_trait]
impl IsoBuilder for TestIso {
    async fn build(&self, seed: &Seed, path: &Path) -> std::result::Result<(), DynError> {
        if let Some(error) = self.error.lock().unwrap().clone() {
            return Err(boxed(&error));
        }
        self.seeds
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), seed.clone());
        Ok(())
    }
}

#[derive(Default)]
struct TestResizer {
    calls: Mutex<Vec<(PathBuf, u64)>>,
    error: Mutex<Option<String>>,
}
#[async_trait]
impl OverlayResizer for TestResizer {
    async fn resize_overlay(&self, path: &Path, disk: u64) -> std::result::Result<(), DynError> {
        self.calls.lock().unwrap().push((path.to_path_buf(), disk));
        if let Some(error) = self.error.lock().unwrap().clone() {
            Err(boxed(&error))
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
struct TestDefiner {
    xml: Mutex<Vec<String>>,
    fail: Mutex<bool>,
}
#[async_trait]
impl Definer for TestDefiner {
    async fn define(&self, xml: &str) -> std::result::Result<(), HypervisorError> {
        self.xml.lock().unwrap().push(xml.into());
        if *self.fail.lock().unwrap() {
            Err(HypervisorError::Remote("define exploded".into()))
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
struct TestClearer(Mutex<Vec<String>>);
#[async_trait]
impl AutostartClearer for TestClearer {
    async fn clear_autostart(&self, name: &str) -> std::result::Result<(), HypervisorError> {
        self.0.lock().unwrap().push(name.into());
        Ok(())
    }
}

#[derive(Default)]
struct TestLog(Mutex<Vec<String>>);
impl LifecycleLogger for TestLog {
    fn info(&self, message: &str) {
        self.0.lock().unwrap().push(format!("INFO {message}"));
    }
    fn warn(&self, message: &str) {
        self.0.lock().unwrap().push(format!("WARN {message}"));
    }
    fn error(&self, message: &str) {
        self.0.lock().unwrap().push(format!("ERROR {message}"));
    }
}

#[derive(Default)]
struct TestSleep(Mutex<Vec<Duration>>);
#[async_trait]
impl Sleep for TestSleep {
    async fn sleep(&self, duration: Duration) {
        self.0.lock().unwrap().push(duration);
    }
}

/// A capacity no test instance comes near, so that only a test that
/// looks for it notices it.
const TEST_CAPACITY: Capacity = Capacity::limited(262_144, 4096);

struct Fixture {
    manager: Manager,
    fake: Arc<Fake>,
    store: Arc<TestStore>,
    images: Arc<TestImages>,
    iso: Arc<TestIso>,
    resizer: Arc<TestResizer>,
    definer: Arc<TestDefiner>,
    clearer: Arc<TestClearer>,
    log: Arc<TestLog>,
    sleep: Arc<TestSleep>,
    /// What the manager's clock says. A test moves it with `advance`.
    clock: Arc<Mutex<time::OffsetDateTime>>,
    _temp: TempDir,
}

impl Fixture {
    fn advance(&self, by: Duration) {
        let mut now = self.clock.lock().unwrap();
        *now += by;
    }
}

fn fixture(with_definer: bool, with_clearer: bool) -> Fixture {
    let fake = Arc::new(Fake::default());
    let store = Arc::new(TestStore::default());
    let iso = Arc::new(TestIso::default());
    let resizer = Arc::new(TestResizer::default());
    let definer = Arc::new(TestDefiner::default());
    let clearer = Arc::new(TestClearer::default());
    let log = Arc::new(TestLog::default());
    let sleep = Arc::new(TestSleep::default());
    let clock = Arc::new(Mutex::new(datetime!(2026-08-10 12:00 UTC)));
    let temp = tempfile::tempdir().unwrap();
    let images = Arc::new(TestImages::new(
        fake.clone(),
        iso.clone(),
        temp.path().to_path_buf(),
    ));
    let iso_for_exists = iso.clone();
    let iso_for_delete = iso.clone();
    let manager = Manager::new(Config {
        definer: with_definer.then(|| definer.clone() as Arc<dyn Definer>),
        autostart_clearer: with_clearer.then(|| clearer.clone() as Arc<dyn AutostartClearer>),
        host_id: HostId(1),
        resizer: Some(resizer.clone()),
        logger: Some(log.clone()),
        nested_enabled: Some(Arc::new(|| (false, "kvm_intel nested is N".into()))),
        sleep: Some(sleep.clone()),
        new_uuid: Some(Arc::new({
            let next = Mutex::new(0_u32);
            move || {
                let mut next = next.lock().unwrap();
                *next += 1;
                InstanceId::from_u128(u128::from(*next))
            }
        })),
        now: Some(Arc::new({
            let clock = clock.clone();
            move || *clock.lock().unwrap()
        })),
        iso_exists: Some(Arc::new(move |path| {
            iso_for_exists.seeds.lock().unwrap().contains_key(path)
        })),
        delete_iso: Some(Arc::new(move |path| {
            let iso = iso_for_delete.clone();
            Box::pin(async move {
                iso.seeds.lock().unwrap().remove(&path);
                Ok(())
            })
        })),
        ..Config::new(
            fake.clone(),
            store.clone(),
            images.clone(),
            iso.clone(),
            Plan::new("10.77.0.0/16").unwrap(),
            temp.path().to_path_buf(),
        )
    })
    .unwrap();
    Fixture {
        manager,
        fake,
        store,
        images,
        iso,
        resizer,
        definer,
        clearer,
        log,
        sleep,
        clock,
        _temp: temp,
    }
}

fn request(owner: User, name: &str) -> NewRequest {
    NewRequest {
        name: name.into(),
        owner,
        host_id: HostId(1),
        ssh_keys: vec!["ssh-ed25519 AAAA test@key".into()],
        image_name: "debian-13".into(),
        arch: None,
        vcpu: 2,
        memory_mib: 2048,
        disk_gib: 20,
        nested: false,
        disable_ksm: false,
        http_port: 0,
    }
}

async fn setup(fixture: &Fixture) -> Instance {
    let owner = fixture.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    fixture.store.add_image(Some(0xaa));
    fixture.manager.create(request(owner, "web")).await.unwrap()
}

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
    // machine runs the instance (MULTI-NODE 7.2). At /24 there is one
    // slot and the guest still gets a /24 address.
    let f = fixture(false, false);
    let instance = setup(&f).await;
    assert_eq!(instance.address, Ipv4Addr::new(10, 77, 0, 2));
    assert_eq!(instance.slot, Some(0));
}

#[tokio::test]
async fn a_new_instance_allocates_inside_its_machines_slot() {
    // At /25 the machine owning slot 1 hands out .129 upwards, never an
    // address from slot 0, and never the .128 subprefix boundary
    // (MULTI-NODE 7.1).
    let f = fixture(false, false);
    {
        let mut data = f.store.data();
        data.runner_prefix = 25;
        data.slots[0].owner_host_id = HostId(2);
        data.slots.push(Slot {
            slot: 1,
            state: SlotState::Active,
            owner_host_id: HostId(1),
            ownership_epoch: 0,
            source_host_id: None,
            destination_host_id: None,
            operation_id: None,
        });
    }
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));

    let instance = f.manager.create(request(owner, "web")).await.unwrap();
    assert_eq!(instance.address, Ipv4Addr::new(10, 77, 0, 129));
    assert_eq!(instance.slot, Some(1));

    // The guest is still configured /24 and keeps the .1 gateway, so it
    // treats the whole user network as on-link (MULTI-NODE 8.1).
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
    // a poll that deployment does not run (MULTI-NODE 12).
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
    // instance is built on the one placement picked (MULTI-NODE 12).
    let f = fixture(false, false);
    {
        let mut data = f.store.data();
        data.placeable_hosts = 2;
        data.chosen_host = Some(HostId(2));
        data.runner_prefix = 25;
        data.slots.push(Slot {
            slot: 1,
            state: SlotState::Active,
            owner_host_id: HostId(2),
            ownership_epoch: 0,
            source_host_id: None,
            destination_host_id: None,
            operation_id: None,
        });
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
    // alone says where the instance runs (MULTI-NODE 7.2).
    assert_eq!(instance.address, Ipv4Addr::new(10, 77, 0, 129));
    assert_eq!(instance.slot, Some(1));
}

#[tokio::test]
async fn a_full_machine_does_not_refuse_a_create_bound_for_an_empty_one() {
    // Capacity belongs to a host (MULTI-NODE 12). Weighing a create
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
    // (MULTI-NODE 13.1).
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

    assert!(
        error.to_string().contains("no room on that machine"),
        "{error}"
    );
    assert!(f.store.data().instances.is_empty(), "the row survived");
    assert!(f.fake.domain("web").is_none());
}

#[tokio::test]
async fn an_action_goes_to_the_machine_that_runs_the_instance() {
    // Starting, stopping, rebooting, and removing all act on the domain,
    // and the domain is on one machine (MULTI-NODE 13.1). The local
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
    // The SSH frontend and the web terminal once started the domain on
    // the controller's own libvirt, which has no such domain when the
    // instance runs on a runner (MULTI-NODE 11.5).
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
    // SPEC 10 step 7 and 11.2: a connection starts the domain and does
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
        error
            .to_string()
            .contains("another machine that cannot be reached"),
        "{error}"
    );
}

/// Asserts that a refused copy touched nothing: no row, no file, no
/// resize on this machine, no work sent to a runner (MULTI-NODE 13.3).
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
    // controller must refuse and never copy or resize its own paths
    // (MULTI-NODE 13.3).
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

    assert!(matches!(error, Error::CopyAcrossMachines(_)), "{error:?}");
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

    assert!(matches!(error, Error::CopyAcrossMachines(_)), "{error:?}");
    assert_copy_left_nothing(&f, before);
}

#[tokio::test]
async fn a_copy_placed_on_another_machine_than_its_source_is_refused() {
    // The row would say host 2 while the overlay copy and resize ran on
    // this machine (MULTI-NODE 13.3).
    let f = fixture(false, false);
    let source = setup(&f).await;
    f.manager.stop(source.uuid).await.unwrap();
    let before = f.store.data().mutations.len();
    let owner = f.store.user_by_id(UserId(1)).await.unwrap();
    let mut request = copy_request(owner, "clone");
    request.host_id = HostId(2);
    request.disk_gib = 30;

    let error = f.manager.copy(source.uuid, request).await.unwrap_err();

    assert!(matches!(error, Error::CopyAcrossMachines(_)), "{error:?}");
    assert_copy_left_nothing(&f, before);
}

#[tokio::test]
async fn a_machine_with_no_slot_cannot_take_an_instance() {
    // A machine that has joined the fleet but has not been given a slot
    // has no address range, so placement onto it is refused rather than
    // silently borrowing another machine's addresses (MULTI-NODE 7.2).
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
    // allocation (MULTI-NODE 17).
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
    f.manager.nested = Arc::new(|| (true, String::new()));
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
    // thing the manager can get wrong is the number it passes (SPEC 6.1).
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
    f.fake.remove("web").await.unwrap();
    f.manager.remove(instance.uuid).await.unwrap();
    assert!(f.store.data().instances.is_empty());
}

#[tokio::test]
async fn remove_is_only_user_driven() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.poll_once().await.unwrap();
    f.manager
        .handle_event(instance.uuid, State::Stopped)
        .await
        .unwrap();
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
    let result = f
        .manager
        .resize(ResizeRequest {
            uuid: instance.uuid,
            vcpu: 2,
            memory_mib: 2048,
            disk_gib: 30,
            nested: false,
        })
        .await
        .unwrap();
    assert_eq!(
        result,
        ResizeResult {
            restart_required: false,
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
        })
        .await
        .unwrap_err();
    assert!(matches!(error, Error::DiskShrink(_)));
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
        })
        .await
        .unwrap();
    assert!(result.restart_required);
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
                nested: true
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
                nested: false
            })
            .await
            .is_err()
    );
    assert!(f.resizer.calls.lock().unwrap().is_empty());
}

fn grow_to_30(uuid: InstanceId) -> ResizeRequest {
    ResizeRequest {
        uuid: uuid.to_owned(),
        vcpu: 2,
        memory_mib: 2048,
        disk_gib: 30,
        nested: false,
    }
}

#[tokio::test]
async fn resize_on_another_machine_grows_the_disk_there() {
    // The controller once ran `qemu-img` on a path of its own for an
    // instance whose disk is on a runner (MULTI-NODE 11.5).
    let f = fixture(false, false);
    let instance = setup(&f).await;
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
    move_to_runner(&f);
    *f.images.disk_error.lock().unwrap() = Some("runner unreachable".into());

    assert!(f.manager.resize(grow_to_30(instance.uuid)).await.is_err());

    assert_eq!(f.store.instance(instance.uuid).await.unwrap().disk_gib, 20);
}

#[tokio::test]
async fn a_failed_local_disk_resize_leaves_the_row_size() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    *f.resizer.error.lock().unwrap() = Some("qemu-img failed".into());

    assert!(f.manager.resize(grow_to_30(instance.uuid)).await.is_err());

    assert_eq!(f.store.instance(instance.uuid).await.unwrap().disk_gib, 20);
}

fn copy_request(owner: User, name: &str) -> NewRequest {
    request(owner, name)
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
        Err(Error::CopySourceRunning(_))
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
        Err(Error::DiskShrink(_))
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
    assert!(!f.manager.overlay_path(InstanceId::from_u128(2)).exists());
}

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
        Err(Error::RenameNeedsStop(_))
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
    assert!(
        f.manager
            .rename(instance.uuid, "api")
            .await
            .unwrap_err()
            .to_string()
            .contains("cannot redefine")
    );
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

/// Moves every instance row to machine 2, a runner, as the copy test does.
fn move_to_runner(f: &Fixture) {
    f.store
        .data()
        .instances
        .iter_mut()
        .for_each(|instance| instance.host_id = HostId(2));
}

#[tokio::test]
async fn rename_on_another_machine_keeps_the_disk() {
    // A rename on a runner once undefined through `Hypervisor::remove`,
    // which on a runner is `RemoveInstance` and deletes the disk. It must
    // redefine on that machine instead (MULTI-NODE 11.5).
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
async fn redefine_on_another_machine_goes_to_that_machine() {
    // A resize that needs a restart redefines the domain. The local
    // definer would put the domain on the controller (MULTI-NODE 11.5).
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

#[tokio::test]
async fn poll_once_finishes_first_boot() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    assert!((f.manager.iso_exists)(
        &f.manager.seed_iso_path(instance.uuid)
    ));
    // Four polls over 90 s are not enough. The fifth, 120 s after the
    // first, finishes the cleanup (SPEC 5.2).
    for _ in 0..4 {
        f.manager.poll_once().await.unwrap();
        assert!(seed_present(&f, &instance));
        f.advance(Duration::from_secs(30));
    }
    f.manager.poll_once().await.unwrap();
    assert!(!seed_present(&f, &instance));
    assert!(!f.definer.xml.lock().unwrap()[0].contains("seed.iso"));
}

fn seed_present(f: &Fixture, instance: &Instance) -> bool {
    (f.manager.iso_exists)(&f.manager.seed_iso_path(instance.uuid))
}

#[tokio::test]
async fn running_for_less_than_two_minutes_keeps_the_seed() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.poll_once().await.unwrap();
    f.advance(FIRST_BOOT_SETTLE - Duration::from_secs(1));
    f.manager.poll_once().await.unwrap();
    assert!(seed_present(&f, &instance));
    assert!(f.definer.xml.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_stop_between_two_polls_starts_the_first_boot_time_again() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.poll_once().await.unwrap();
    f.advance(Duration::from_secs(90));
    // The guest stops before cloud-init is known to have read the seed.
    f.fake.stop("web").await.unwrap();
    f.manager.poll_once().await.unwrap();
    f.fake.start("web").await.unwrap();
    f.advance(Duration::from_secs(60));
    f.manager.poll_once().await.unwrap(); // the time starts here
    f.advance(Duration::from_secs(60));
    f.manager.poll_once().await.unwrap();
    assert!(seed_present(&f, &instance), "only 60 s of unbroken running");
    f.advance(Duration::from_secs(60));
    f.manager.poll_once().await.unwrap();
    assert!(!seed_present(&f, &instance));
}

#[tokio::test]
async fn a_domain_that_is_not_listed_starts_the_first_boot_time_again() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.poll_once().await.unwrap();
    f.advance(Duration::from_secs(100));
    let domain = f.fake.domain("web").unwrap();
    f.fake.remove("web").await.unwrap();
    f.manager.poll_once().await.unwrap();
    f.fake.set_domain(domain);
    f.advance(Duration::from_secs(100));
    f.manager.poll_once().await.unwrap();
    assert!(seed_present(&f, &instance));
}

#[tokio::test]
async fn poll_once_skips_first_boot_while_stopped() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.fake.stop("web").await.unwrap();
    f.manager.poll_once().await.unwrap();
    assert!((f.manager.iso_exists)(
        &f.manager.seed_iso_path(instance.uuid)
    ));
}

#[tokio::test]
async fn handle_event() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager
        .handle_event(instance.uuid, State::Stopped)
        .await
        .unwrap();
    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Stopped
    );
    f.manager
        .handle_event(InstanceId::from_u128(999), State::Running)
        .await
        .unwrap();
}

#[tokio::test]
async fn handle_event_running_finishes_first_boot() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager
        .handle_event(instance.uuid, State::Running)
        .await
        .unwrap();
    // The first event only starts the time (SPEC 5.2).
    assert!(seed_present(&f, &instance));
    f.advance(FIRST_BOOT_SETTLE);
    f.manager
        .handle_event(instance.uuid, State::Running)
        .await
        .unwrap();
    assert!(!seed_present(&f, &instance));
}

#[tokio::test]
async fn a_stopped_event_breaks_the_first_boot_run() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    let uuid = instance.uuid;
    f.manager.handle_event(uuid, State::Running).await.unwrap();
    f.advance(Duration::from_secs(100));
    f.manager.handle_event(uuid, State::Stopped).await.unwrap();
    f.advance(Duration::from_secs(100));
    f.manager.handle_event(uuid, State::Running).await.unwrap();
    f.advance(Duration::from_secs(100));
    f.manager.handle_event(uuid, State::Running).await.unwrap();
    assert!(seed_present(&f, &instance));
}

#[tokio::test]
async fn a_finished_cleanup_drops_the_first_boot_entry() {
    let f = fixture(true, false);
    setup(&f).await;
    f.manager.poll_once().await.unwrap();
    assert_eq!(f.manager.first_running.lock().unwrap().len(), 1);
    f.advance(FIRST_BOOT_SETTLE);
    f.manager.poll_once().await.unwrap();
    assert!(f.manager.first_running.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_remove_drops_the_first_boot_entry() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    f.manager.poll_once().await.unwrap();
    f.manager.remove(instance.uuid).await.unwrap();
    assert!(f.manager.first_running.lock().unwrap().is_empty());
}

#[tokio::test]
async fn first_boot_without_definer_still_deletes_iso() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.manager.finish_first_boot(&instance).await.unwrap();
    assert!(!(f.manager.iso_exists)(
        &f.manager.seed_iso_path(instance.uuid)
    ));
    assert!(
        f.log
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("cannot redefine"))
    );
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
    poller.await.unwrap();
    assert!(
        f.fake
            .calls()
            .iter()
            .filter(|call| call.as_str() == "list ")
            .count()
            >= 1
    );
}

async fn seed_restore(f: &Fixture, count: usize) -> Vec<Instance> {
    let owner = f.store.add_user(UserId(1), "a", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    let mut result = Vec::new();
    for index in 0..count {
        let instance = f
            .manager
            .create(request(owner.clone(), &format!("vm{index}")))
            .await
            .unwrap();
        f.fake.stop(&instance.name).await.unwrap();
        f.store
            .set_observed_state(instance.uuid, State::Stopped)
            .await
            .unwrap();
        result.push(instance);
    }
    result
}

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
    async fn start(&self, name: &str) -> std::result::Result<(), HypervisorError> {
        if self.never_running {
            Ok(())
        } else {
            self.fake.start(name).await
        }
    }
    async fn stop(&self, name: &str) -> std::result::Result<StopResult, HypervisorError> {
        self.fake.stop(name).await
    }
    async fn reboot(&self, name: &str) -> std::result::Result<(), HypervisorError> {
        self.fake.reboot(name).await
    }
    async fn remove(&self, name: &str) -> std::result::Result<(), HypervisorError> {
        self.fake.remove(name).await
    }
    async fn list(&self) -> std::result::Result<Vec<DomainInfo>, HypervisorError> {
        self.fake.list().await
    }
    async fn state(&self, name: &str) -> std::result::Result<State, HypervisorError> {
        *self.checks.lock().unwrap() += 1;
        self.fake.state(name).await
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

#[tokio::test]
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
    f.manager.restore().await.unwrap();
    assert_eq!(f.store.data().instances.len(), 2);
    assert!(!f.sleep.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn restore_clears_autostart() {
    let f = fixture(false, true);
    seed_restore(&f, 2).await;
    f.manager.restore().await.unwrap();
    assert_eq!(f.clearer.0.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn restore_logs_progress() {
    let f = fixture(false, false);
    seed_restore(&f, 1).await;
    f.manager.restore().await.unwrap();
    let log = f.log.0.lock().unwrap().join("\n");
    assert!(log.contains("batch 1"));
    assert!(log.contains("complete"));
}

#[tokio::test]
async fn restore_nothing_to_do() {
    let f = fixture(false, false);
    f.manager.restore().await.unwrap();
    assert!(
        f.log
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("nothing to start"))
    );
}

#[derive(Default)]
struct RecordingRunner {
    calls: Mutex<Vec<Vec<String>>>,
    fail: Mutex<bool>,
}
#[async_trait]
impl CommandRunner for RecordingRunner {
    async fn run(&self, name: &OsStr, args: &[OsString]) -> std::result::Result<Vec<u8>, RunError> {
        let mut call = vec![name.to_string_lossy().into_owned()];
        call.extend(args.iter().map(|arg| arg.to_string_lossy().into_owned()));
        self.calls.lock().unwrap().push(call);
        if *self.fail.lock().unwrap() {
            Err(RunError::new(boxed("exit 1"), b"image is locked".to_vec()))
        } else {
            Ok(Vec::new())
        }
    }
}

#[tokio::test]
async fn qemu_img_resizer() {
    let runner = Arc::new(RecordingRunner::default());
    let resizer = QemuImgResizer::default().with_runner(runner.clone());
    resizer
        .resize_overlay(Path::new("/tmp/test.qcow2"), 30)
        .await
        .unwrap();
    assert_eq!(
        runner.calls.lock().unwrap()[0],
        ["qemu-img", "resize", "/tmp/test.qcow2", "30G"]
    );
}

#[tokio::test]
async fn qemu_img_resizer_custom_binary() {
    let runner = Arc::new(RecordingRunner::default());
    let resizer = QemuImgResizer::default()
        .with_runner(runner.clone())
        .with_qemu_img("/opt/qemu-img");
    resizer.resize_overlay(Path::new("disk"), 5).await.unwrap();
    assert_eq!(runner.calls.lock().unwrap()[0][0], "/opt/qemu-img");
}

#[tokio::test]
async fn qemu_img_resizer_failure() {
    let runner = Arc::new(RecordingRunner::default());
    *runner.fail.lock().unwrap() = true;
    let error = QemuImgResizer::default()
        .with_runner(runner)
        .resize_overlay(Path::new("disk"), 5)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("qemu-img resize"));
    assert!(error.to_string().contains("image is locked"));
}

#[tokio::test]
async fn qemu_img_resizer_rejects_non_positive() {
    let runner = Arc::new(RecordingRunner::default());
    let resizer = QemuImgResizer::default().with_runner(runner.clone());
    assert!(resizer.resize_overlay(Path::new("disk"), 0).await.is_err());
    assert!(runner.calls.lock().unwrap().is_empty());
}

#[test]
fn new_manager_requires_a_storage_dir() {
    // Every dependency is a `Config::new` argument, so the type system
    // enforces it. A path is a value, and an empty one is refused.
    let config = |storage_dir: PathBuf| {
        Config::new(
            Arc::new(Fake::default()),
            Arc::new(TestStore::default()),
            Arc::new(TestImages::new(
                Arc::new(Fake::default()),
                Arc::new(TestIso::default()),
                PathBuf::new(),
            )),
            Arc::new(TestIso::default()),
            Plan::new("10.77.0.0/16").unwrap(),
            storage_dir,
        )
    };
    let temp = tempfile::tempdir().unwrap();
    assert!(Manager::new(config(temp.path().into())).is_ok());
    assert!(matches!(
        Manager::new(config(PathBuf::new())),
        Err(Error::Config(_))
    ));
}

/// Zero keeps its meaning (SPEC 7.2): a zero cooldown is no cooldown, not
/// a request for the default. A zero that has no meaning is refused.
#[test]
fn manager_takes_values_as_given() {
    let build = |edit: fn(&mut Config)| {
        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::new(
            Arc::new(Fake::default()),
            Arc::new(TestStore::default()),
            Arc::new(TestImages::new(
                Arc::new(Fake::default()),
                Arc::new(TestIso::default()),
                PathBuf::new(),
            )),
            Arc::new(TestIso::default()),
            Plan::new("10.77.0.0/16").unwrap(),
            temp.path().into(),
        );
        edit(&mut config);
        Manager::new(config)
    };
    let manager = build(|config| config.name_cooldown = Duration::ZERO).unwrap();
    assert_eq!(manager.cooldown, Duration::ZERO);
    assert!(build(|config| config.batch_size = 0).is_err());
    assert!(build(|config| config.dns.clear()).is_err());
    assert!(build(|config| config.poll_interval = Duration::ZERO).is_err());
    assert!(build(|config| config.start_poll_interval = Duration::ZERO).is_err());
    assert!(build(|config| config.start_timeout = Duration::ZERO).is_err());
}

#[test]
fn manager_defaults() {
    let f = fixture(false, false);
    assert_eq!(f.manager.batch_size, 4);
    assert_eq!(f.manager.cooldown, Duration::from_secs(86400));
    assert_eq!(f.manager.poll_every, Duration::from_secs(30));
    assert!(
        f.manager
            .overlay_path(InstanceId::from_u128(0xabc))
            .ends_with("00000000-0000-0000-0000-000000000abc.qcow2")
    );
}

#[test]
fn random_uuid() {
    let mut seen = std::collections::HashSet::new();
    for _ in 0..100 {
        let id = super::manager::random_uuid();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert!(seen.insert(id));
    }
}

#[tokio::test]
async fn rename_waits_for_a_concurrent_start() {
    // A start between the stopped check and the undefine of a rename
    // once powered off a running guest (SPEC 7.3).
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

#[tokio::test]
async fn copy_waits_for_a_concurrent_start_of_the_source() {
    // A start of the source while its disk is copied gives a torn copy
    // (SPEC 15).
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
async fn remove_waits_for_create() {
    // A remove during a create once deleted the row, and the create then
    // started a domain that had no row (SPEC 11.1).
    let f = fixture(false, false);
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *f.images.gate.lock().unwrap() = Some((entered.clone(), release.clone()));
    let uuid = InstanceId::from_u128(1);

    let (created, removed, ()) = tokio::join!(
        f.manager.create(request(owner, "web")),
        async {
            entered.notified().await;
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
async fn first_boot_cleanup_uses_the_current_row() {
    // The poller holds a row from before a resize. Building the XML from
    // it put the old size back (SPEC 5.2, 11.1).
    let f = fixture(true, false);
    let stale = setup(&f).await;
    f.manager
        .resize(ResizeRequest {
            uuid: stale.uuid,
            vcpu: 4,
            memory_mib: 4096,
            disk_gib: 20,
            nested: false,
        })
        .await
        .unwrap();

    f.manager.poll_once().await.unwrap();
    f.advance(FIRST_BOOT_SETTLE);
    f.manager.poll_once().await.unwrap();

    let xml = f.definer.xml.lock().unwrap().last().unwrap().clone();
    assert!(xml.contains(">4096<"), "{xml}");
}

#[tokio::test]
async fn poll_once_marks_a_row_without_a_domain_stopped() {
    // Libvirt is authoritative (SPEC 12). A row whose domain is gone must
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
    f.manager
        .restoring
        .store(true, std::sync::atomic::Ordering::SeqCst);

    f.manager.poll_once().await.unwrap();
    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Starting
    );

    // The protection ends with the restore, so nothing stays stuck.
    f.manager
        .restoring
        .store(false, std::sync::atomic::Ordering::SeqCst);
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
    f.manager
        .restoring
        .store(true, std::sync::atomic::Ordering::SeqCst);

    f.manager.poll_once().await.unwrap();

    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Stopped
    );
}

#[tokio::test]
async fn restore_skips_a_row_without_a_domain() {
    // Writing `starting` for a row with no domain leaves a row that no
    // start can fix (SPEC 11.2, 12).
    let f = fixture(false, false);
    let instances = seed_restore(&f, 1).await;
    f.fake.remove("vm0").await.unwrap();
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
    let log = f.log.0.lock().unwrap().join("\n");
    assert!(log.contains("bentod reconcile"), "{log}");
}

#[tokio::test]
async fn restore_skips_an_instance_that_changed_while_queued() {
    // A `stop` or `rm` that lands during an earlier start must win over
    // the list that restore read at its start (SPEC 11.1, 11.2).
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
async fn resize_redefine_failure_reverts_the_row() {
    // A failed redefine must not leave the new figures in the row, or a
    // retry sees nothing to change and skips the redefine (SPEC 11.1).
    let f = fixture(true, false);
    let instance = setup(&f).await;
    *f.definer.fail.lock().unwrap() = true;
    let request = ResizeRequest {
        uuid: instance.uuid,
        vcpu: 4,
        memory_mib: 4096,
        disk_gib: 30,
        nested: false,
    };

    f.manager.resize(request.clone()).await.unwrap_err();

    let row = f.store.instance(instance.uuid).await.unwrap();
    assert_eq!((row.vcpu, row.memory_mib, row.nested), (2, 2048, false));
    // The file did grow, so the row keeps the size the file has.
    assert_eq!(row.disk_gib, 30);

    *f.definer.fail.lock().unwrap() = false;
    let retry = f.manager.resize(request).await.unwrap();
    assert!(retry.restart_required);
}

#[tokio::test]
async fn two_connections_start_a_stopped_instance_without_an_error() {
    // Libvirt refuses to start a domain that already runs. The second
    // session sees a stale `stopped` row, and must not fail (SPEC 10
    // step 7).
    let f = fixture(false, false);
    let instance = setup(&f).await;
    f.fake.stop("web").await.unwrap();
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

fn place_on_runner(f: &Fixture) {
    let mut data = f.store.data();
    data.placeable_hosts = 2;
    data.chosen_host = Some(HostId(2));
    data.slots[0].owner_host_id = HostId(2);
}

#[tokio::test]
async fn a_lost_reply_from_a_runner_does_not_leave_a_domain_without_a_row() {
    // The runner can finish a create after the controller gave up on its
    // reply. Deleting the row then leaves a running domain that nothing
    // owns (MULTI-NODE 14.1).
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
    // (MULTI-NODE 14.1).
    let f = fixture(false, false);
    place_on_runner(&f);
    *f.images.error.lock().unwrap() = Some("timed out".into());
    f.images.unreachable.lock().unwrap().push(HostId(2));
    let owner = f.store.add_user(UserId(1), "amber", "10.77.0.0/24");
    f.store.add_image(Some(0xaa));

    let error = f.manager.create(request(owner, "web")).await.unwrap_err();

    assert!(error.to_string().contains("timed out"), "{error}");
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

// ---- the `provisioning` state (SPEC 11.2) ----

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
async fn a_kept_row_is_a_plain_stopped_instance_that_restore_does_not_start() {
    // A failed create on a machine that cannot be reached keeps its row
    // (MULTI-NODE 14.1). The row must not be started by a later restore,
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

/// Makes a row look like one that a crash or a failed create left.
async fn leave_provisioning(f: &Fixture, instance: &Instance) {
    f.store
        .set_observed_state(instance.uuid, State::Provisioning)
        .await
        .unwrap();
}

fn is_still_provisioning<T: std::fmt::Debug>(result: Result<T>) -> bool {
    matches!(result, Err(Error::StillProvisioning(_)))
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
    f.fake.remove("web").await.unwrap();

    f.manager.remove(instance.uuid).await.unwrap();

    assert!(f.store.data().instances.is_empty());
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
    let instance = setup(&f).await;
    leave_provisioning(&f, &instance).await;
    f.fake.remove("web").await.unwrap();

    f.manager.restore().await.unwrap();

    let row = f.store.instance(instance.uuid).await.unwrap();
    assert_eq!(
        (row.state, row.desired_state),
        (State::Stopped, DesiredState::Stopped)
    );
    // SPEC 11.1: Bento does not delete on its own.
    assert_eq!(f.store.data().instances.len(), 1);
    assert!(!f.fake.calls().iter().any(|call| call.starts_with("start ")));
    let log = f.log.0.lock().unwrap().join("\n");
    assert!(log.contains("web") && log.contains("remove it"), "{log}");
}

#[tokio::test]
async fn restore_leaves_a_provisioning_row_whose_create_runs_in_this_process() {
    let f = fixture(false, false);
    let instance = setup(&f).await;
    leave_provisioning(&f, &instance).await;
    let _create_holds_the_lock = f.manager.lock_instance(instance.uuid).await;

    f.manager.restore().await.unwrap();

    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Provisioning
    );
}

#[tokio::test]
async fn poll_leaves_a_provisioning_row_alone() {
    let f = fixture(true, false);
    let instance = setup(&f).await;
    leave_provisioning(&f, &instance).await;

    // The domain exists and runs: no state write, no first-boot timer.
    f.manager.poll_once().await.unwrap();
    f.advance(FIRST_BOOT_SETTLE);
    f.manager.poll_once().await.unwrap();
    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Provisioning
    );
    assert!(seed_present(&f, &instance));
    assert!(f.manager.first_running.lock().unwrap().is_empty());

    // No domain: the row is not "stopped" either.
    f.fake.remove("web").await.unwrap();
    f.manager.poll_once().await.unwrap();
    assert_eq!(
        f.store.instance(instance.uuid).await.unwrap().state,
        State::Provisioning
    );
}

// ---- restore for one machine (MULTI-NODE 14.3) ----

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
    f.fake.remove("vm0").await.unwrap();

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
async fn two_restores_of_one_machine_start_a_vm_once() {
    let f = fixture(false, false);
    let instances = seed_restore(&f, 1).await;
    move_to_runner(&f);
    // Both calls read the queue, then wait for the lock. The one that
    // gets it second must read the row again and see `starting`.
    let held = f.manager.lock_instance(instances[0].uuid).await;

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
