use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bento_cloudinit::Seed;
use bento_hypervisor::{
    AutostartClearer, Definer, DomainInfo, Error as HypervisorError, Fake, FakeDomain, Hypervisor,
    NestedState, StopResult,
};
use bento_network::Plan;
use bento_types::{
    Arch, Capacity, Checksum, Deployment, DesiredState, HardwareState, HostId, Image, ImageSource,
    ImageVersion, Instance, InstanceId, Placing, Slot, SlotNumber, SlotState, State, User, UserId,
};
use tempfile::TempDir;
use time::macros::datetime;

use crate::first_boot::{FirstBoot, SETTLE};
use crate::manager::lock;
use crate::*;

mod actions;
mod build;
mod copy;
mod create;
mod poll;
mod rename;
mod restore;

fn boxed(message: &str) -> SeamError {
    Box::new(io::Error::other(message.to_string()))
}

struct StoreData {
    /// The deployment slot division and who owns each slot. The default matches a single-machine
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
            slots: vec![Slot::new(SlotNumber(0), HostId(1))],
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

/// Like the real store: a domain that is off has no old hardware.
fn set_state(item: &mut Instance, state: State) {
    item.state = state;
    if state == State::Stopped {
        item.hardware = HardwareState::Current;
    }
}

#[async_trait]
impl Store for TestStore {
    async fn create_instance(
        &self,
        instance: Instance,
        _: Duration,
        capacity: Capacity,
    ) -> std::result::Result<(), SeamError> {
        let mut data = self.data();
        data.seen_capacity = Some(capacity);
        data.mutations.push(format!("create {}", instance.name));
        if let Some(error) = &data.create_error {
            return Err(boxed(error));
        }
        data.instances.push(instance);
        Ok(())
    }
    async fn delete_instance(&self, uuid: InstanceId) -> std::result::Result<Instance, SeamError> {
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
    async fn instance(&self, uuid: InstanceId) -> std::result::Result<Instance, SeamError> {
        self.data()
            .instances
            .iter()
            .find(|item| item.uuid == uuid)
            .cloned()
            .ok_or_else(|| boxed("not found"))
    }
    async fn instances(&self) -> std::result::Result<Vec<Instance>, SeamError> {
        Ok(self.data().instances.clone())
    }
    async fn instances_on_host(
        &self,
        host_id: HostId,
    ) -> std::result::Result<Vec<Instance>, SeamError> {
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
    ) -> std::result::Result<Vec<Instance>, SeamError> {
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
    ) -> std::result::Result<bool, SeamError> {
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
    ) -> std::result::Result<Vec<Instance>, SeamError> {
        Ok(self
            .data()
            .instances
            .iter()
            .filter(|item| item.host_id == host_id && item.state == State::Provisioning)
            .cloned()
            .collect())
    }
    async fn image(&self, name: &str) -> std::result::Result<Image, SeamError> {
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
    ) -> std::result::Result<Option<ImageVersion>, SeamError> {
        Ok(self
            .data()
            .held
            .get(&(host_id, image_name.to_owned()))
            .cloned())
    }
    async fn host_capacity(&self, host_id: HostId) -> std::result::Result<Capacity, SeamError> {
        // Every machine has the same generous ceiling unless a test says
        // otherwise, so only a test about capacity sees one.
        Ok(self
            .data()
            .capacities
            .get(&host_id)
            .copied()
            .unwrap_or(TEST_CAPACITY))
    }

    async fn choose_host(&self, want: Placing) -> std::result::Result<Placed, SeamError> {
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

    async fn placeable_hosts(&self) -> std::result::Result<usize, SeamError> {
        Ok(self.data().placeable_hosts)
    }

    async fn deployment(&self) -> std::result::Result<Deployment, SeamError> {
        Ok(Deployment {
            runner_prefix: self.data().runner_prefix,
        })
    }

    async fn slots(&self) -> std::result::Result<Vec<Slot>, SeamError> {
        Ok(self.data().slots.clone())
    }

    async fn user_by_id(&self, id: UserId) -> std::result::Result<User, SeamError> {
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
    ) -> std::result::Result<(), SeamError> {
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
    ) -> std::result::Result<(), SeamError> {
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
    ) -> std::result::Result<(), SeamError> {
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
    ) -> std::result::Result<(), SeamError> {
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
    ) -> std::result::Result<(), SeamError> {
        let mut data = self.data();
        data.mutations.push(format!("observed {uuid} {state}"));
        let item = data
            .instances
            .iter_mut()
            .find(|item| item.uuid == uuid)
            .ok_or_else(|| boxed("not found"))?;
        set_state(item, state);
        Ok(())
    }
    async fn set_hardware_state(
        &self,
        uuid: InstanceId,
        hardware: HardwareState,
    ) -> std::result::Result<(), SeamError> {
        let mut data = self.data();
        data.mutations.push(format!("hardware {uuid} {hardware}"));
        data.instances
            .iter_mut()
            .find(|item| item.uuid == uuid)
            .ok_or_else(|| boxed("not found"))?
            .hardware = hardware;
        Ok(())
    }
    async fn update_observed_states(
        &self,
        states: HashMap<InstanceId, State>,
    ) -> std::result::Result<(), SeamError> {
        let mut data = self.data();
        data.mutations
            .push(format!("observed-batch {}", states.len()));
        for item in &mut data.instances {
            // Like the real store, the poll write leaves a row that a
            // create still owns alone.
            if item.state != State::Provisioning
                && let Some(state) = states.get(&item.uuid)
            {
                set_state(item, *state);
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
    /// runner does when its reply is lost.
    lose_reply: Mutex<bool>,
    /// Every copy sent to another machine, in order.
    copied: Mutex<Vec<CopySpec>>,
    /// Makes `copy` report a timeout while the machine still builds. The
    /// build ends before the next `discard`, as the runner's lock has it.
    copy_times_out: Mutex<bool>,
    unfinished: Mutex<Option<CopySpec>>,
    /// Makes a `discard` end without an answer.
    discard_fails: std::sync::atomic::AtomicBool,
    /// Makes `provision` announce itself and wait, so a test can run
    /// another action while a create is in flight.
    gate: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// The machine this fake stands for. Only work aimed here reaches
    /// the hypervisor, as with the real one.
    fake: Arc<Fake>,
    /// The seed image is written by the machine that builds the
    /// instance, so this fake writes it.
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
            copied: Mutex::new(Vec::new()),
            copy_times_out: Mutex::new(false),
            unfinished: Mutex::new(None),
            discard_fails: std::sync::atomic::AtomicBool::new(false),
            gate: Mutex::new(None),
            fake,
            iso,
            storage_dir,
        }
    }

    /// Where a runner keeps the files of a copy, apart from this machine's.
    fn runner_dir(&self) -> PathBuf {
        self.storage_dir.join("runner")
    }

    /// What a runner does for a copy, with the disk of the source.
    async fn build_copy(&self, spec: &CopySpec) -> std::result::Result<State, SeamError> {
        let new = &spec.provision.instance;
        let source = self.storage_dir.join(format!("{}.qcow2", spec.source.uuid));
        tokio::fs::create_dir_all(self.runner_dir()).await?;
        tokio::fs::copy(
            source,
            self.runner_dir().join(format!("{}.qcow2", new.uuid)),
        )
        .await?;
        self.fake.set_domain(FakeDomain {
            name: new.name.clone(),
            uuid: new.uuid,
            xml: String::new(),
            state: State::Running,
            autostart: false,
        });
        Ok(State::Running)
    }
}

#[async_trait]
impl Fleet for TestImages {
    async fn copy(&self, spec: &CopySpec) -> std::result::Result<State, SeamError> {
        self.copied.lock().unwrap().push(spec.clone());
        if let Some(error) = self.error.lock().unwrap().clone() {
            return Err(boxed(&error));
        }
        if *self.copy_times_out.lock().unwrap() {
            *self.unfinished.lock().unwrap() = Some(spec.clone());
            return Err(boxed("timed out"));
        }
        self.build_copy(spec).await
    }

    async fn discard(&self, instance: &Instance) -> std::result::Result<(), SeamError> {
        let unfinished = self.unfinished.lock().unwrap().take();
        if let Some(spec) = unfinished {
            self.build_copy(&spec).await?;
        }
        if self.discard_fails.load(std::sync::atomic::Ordering::SeqCst)
            || self.unreachable.lock().unwrap().contains(&instance.host_id)
        {
            return Err(boxed("runner unreachable"));
        }
        let domains = self.fake.list().await?;
        if let Some(domain) = domains.iter().find(|one| one.uuid == instance.uuid) {
            self.fake.remove(&domain.name, domain.uuid).await?;
        }
        self.unwind(instance.uuid).await;
        let copied = self.runner_dir().join(format!("{}.qcow2", instance.uuid));
        let _ = tokio::fs::remove_file(copied).await;
        Ok(())
    }

    async fn provision(&self, spec: &ProvisionSpec) -> std::result::Result<State, SeamError> {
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
    ) -> std::result::Result<(), SeamError> {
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
        // `remove` deletes the files, as a runner's does.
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
    ) -> std::result::Result<(), SeamError> {
        self.disk_resized
            .lock()
            .unwrap()
            .push(format!("{host_id} {} {disk_gib}", instance.uuid));
        match self.disk_error.lock().unwrap().clone() {
            Some(error) => Err(boxed(&error)),
            None => Ok(()),
        }
    }

    async fn redefine(&self, spec: &RedefineSpec) -> std::result::Result<State, SeamError> {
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
            self.fake.virsh_remove(previous)?;
            domain.name.clone_from(name);
            domain.xml = format!("<name>{name}</name>");
            self.fake.set_domain(domain);
        }
        Ok(State::Stopped)
    }
}

/// The hypervisor of another machine, reached through its runner. It is
/// the shared fake, except that `remove` also deletes the overlay and the
/// seed image, because a runner's `RemoveInstance` does.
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
    async fn start(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<(), HypervisorError> {
        self.fake.start(name, uuid).await
    }
    async fn stop(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<bento_hypervisor::StopResult, HypervisorError> {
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
        self.fake.remove(name, uuid).await?;
        for file in [format!("{uuid}.qcow2"), format!("{uuid}-seed.iso")] {
            let _ = tokio::fs::remove_file(self.storage_dir.join(file)).await;
        }
        Ok(())
    }
    async fn list(&self) -> std::result::Result<Vec<DomainInfo>, HypervisorError> {
        self.fake.list().await
    }
    async fn state(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<State, HypervisorError> {
        self.fake.state(name, uuid).await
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
    async fn start(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<(), HypervisorError> {
        self.fake.start(name, uuid).await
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
        let answer = self.fake.state(name, uuid).await;
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        answer
    }
}

impl TestImages {
    /// A machine removes its own partial work before it reports a failure.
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
    async fn build(&self, seed: &Seed, path: &Path) -> std::result::Result<(), SeamError> {
        if let Some(error) = self.error.lock().unwrap().clone() {
            return Err(boxed(&error));
        }
        tokio::fs::write(path, b"seed").await?;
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
    async fn resize_overlay(&self, path: &Path, disk: u64) -> std::result::Result<(), SeamError> {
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
    _temp: TempDir,
}

fn nested_off() -> Arc<dyn NestedProbe> {
    Arc::new(FixedNested(NestedState::Off(PathBuf::from(
        "/sys/module/kvm_intel/parameters/nested",
    ))))
}

fn fixture(with_definer: bool, with_clearer: bool) -> Fixture {
    build_fixture(with_definer, with_clearer, |_| {})
}

/// A fixture whose manager settings `tune` changes first.
fn fixture_with(tune: impl FnOnce(&mut Config)) -> Fixture {
    build_fixture(true, false, tune)
}

fn build_fixture(
    with_definer: bool,
    with_clearer: bool,
    tune: impl FnOnce(&mut Config),
) -> Fixture {
    let fake = Arc::new(Fake::default());
    let store = Arc::new(TestStore::default());
    let iso = Arc::new(TestIso::default());
    let resizer = Arc::new(TestResizer::default());
    let definer = Arc::new(TestDefiner::default());
    let clearer = Arc::new(TestClearer::default());
    let temp = tempfile::tempdir().unwrap();
    let images = Arc::new(TestImages::new(
        fake.clone(),
        iso.clone(),
        temp.path().to_path_buf(),
    ));
    let mut config = Config {
        definer: with_definer.then(|| definer.clone() as Arc<dyn Definer>),
        autostart_clearer: with_clearer.then(|| clearer.clone() as Arc<dyn AutostartClearer>),
        host_id: HostId(1),
        resizer: resizer.clone(),
        nested: nested_off(),
        ..Config::new(
            fake.clone(),
            store.clone(),
            images.clone(),
            iso.clone(),
            Plan::new("10.77.0.0/16").unwrap(),
            temp.path().to_path_buf(),
        )
    };
    tune(&mut config);
    let manager = Manager::new(config).unwrap();
    Fixture {
        manager,
        fake,
        store,
        images,
        iso,
        resizer,
        definer,
        clearer,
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

fn seed_present(f: &Fixture, instance: &Instance) -> bool {
    f.manager.seed_iso_path(instance.uuid).exists()
}

/// Moves every instance row to machine 2, a runner.
fn move_to_runner(f: &Fixture) {
    f.store
        .data()
        .instances
        .iter_mut()
        .for_each(|instance| instance.host_id = HostId(2));
}

/// Lets placement pick machine 2, which owns the only slot.
fn place_on_runner(f: &Fixture) {
    let mut data = f.store.data();
    data.placeable_hosts = 2;
    data.chosen_host = Some(HostId(2));
    data.slots[0].owner_host_id = HostId(2);
}

fn grow_to_30(uuid: InstanceId) -> ResizeRequest {
    ResizeRequest {
        uuid,
        vcpu: 2,
        memory_mib: 2048,
        disk_gib: 30,
        nested: false,
        apply: Apply::AtRestart,
    }
}

fn copy_request(owner: User, name: &str) -> NewRequest {
    request(owner, name)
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

/// Makes `count` stopped, desired-running instances for a restore.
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
        f.fake.virsh_stop(&instance.name).unwrap();
        f.store
            .set_observed_state(instance.uuid, State::Stopped)
            .await
            .unwrap();
        result.push(instance);
    }
    result
}

/// Marks this machine as restoring, as a running restore does.
fn set_restoring(f: &Fixture, on: bool) {
    let mut hosts = lock(&f.manager.restoring);
    if on {
        hosts.insert(HostId(1), 1);
    } else {
        hosts.remove(&HostId(1));
    }
}

/// Captures what `tracing` records on this thread, to assert the hints an
/// operator reads.
///
/// One global subscriber writes into a per-thread buffer. Scoped subscribers
/// (`set_default`) race on the global callsite interest cache when tests run
/// in parallel, and an event could then go unrecorded.
#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

thread_local! {
    static CAPTURE: std::cell::RefCell<Option<LogBuffer>> = const { std::cell::RefCell::new(None) };
}

struct ThreadWriter;

impl io::Write for ThreadWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        CAPTURE.with(|capture| {
            if let Some(buffer) = capture.borrow().as_ref() {
                buffer.0.lock().unwrap().extend_from_slice(bytes);
            }
        });
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Stops capturing on this thread when dropped.
struct CaptureGuard;

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        CAPTURE.with(|capture| capture.borrow_mut().take());
    }
}

fn capture_logs() -> (LogBuffer, CaptureGuard) {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(|| ThreadWriter)
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("one global subscriber");
    });
    let buffer = LogBuffer::default();
    CAPTURE.with(|capture| *capture.borrow_mut() = Some(buffer.clone()));
    (buffer, CaptureGuard)
}
