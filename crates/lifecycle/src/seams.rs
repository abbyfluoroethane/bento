//! The seams between lifecycle and the rest of the system: the data layer,
//! the machines, and the host tools. Each has an in-memory fake in the tests.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bento_cloudinit::Seed;
use bento_hypervisor::{Hypervisor, NestedState};
use bento_types::{
    Capacity, Deployment, DesiredState, HardwareState, HostId, Image, ImageVersion, Instance,
    InstanceId, Placing, Slot, State, User, UserId,
};

use crate::SeamError;

type SeamResult<T> = std::result::Result<T, SeamError>;

/// The data layer, as lifecycle needs it.
#[async_trait]
pub trait Store: Send + Sync {
    /// Runs the name cooldown, the host capacity check, and the insert in
    /// one transaction.
    async fn create_instance(
        &self,
        instance: Instance,
        cooldown: Duration,
        capacity: Capacity,
    ) -> SeamResult<()>;
    /// Deletes the row, cascades shares, and releases the name in one
    /// transaction.
    async fn delete_instance(&self, uuid: InstanceId) -> SeamResult<Instance>;
    async fn instance(&self, uuid: InstanceId) -> SeamResult<Instance>;
    async fn instances(&self) -> SeamResult<Vec<Instance>>;
    async fn instances_on_host(&self, host_id: HostId) -> SeamResult<Vec<Instance>>;
    /// One host's desired-running, observed-stopped instances.
    async fn instances_to_restore(&self, host_id: HostId) -> SeamResult<Vec<Instance>>;
    /// Ends `provisioning` for a row that a create or a copy built. It
    /// changes a row only while it is `provisioning`, and says whether it
    /// did.
    async fn finish_provisioning(&self, uuid: InstanceId, observed: State) -> SeamResult<bool>;
    /// One host's rows that are still `provisioning`: a create that runs
    /// now, or one that a crash cut short.
    async fn provisioning_instances(&self, host_id: HostId) -> SeamResult<Vec<Instance>>;
    async fn image(&self, name: &str) -> SeamResult<Image>;
    /// The version one machine backs new instances of an image with, if it
    /// holds one.
    async fn host_current_version(
        &self,
        host_id: HostId,
        image_name: &str,
    ) -> SeamResult<Option<ImageVersion>>;
    /// The ceiling of one machine. An instance is weighed against the
    /// machine it runs on, never against the controller's.
    async fn host_capacity(&self, host_id: HostId) -> SeamResult<Capacity>;
    /// Chooses the machine for a new instance and the version of the image
    /// it holds. Refuses when no machine can take the instance, naming each
    /// machine it rejected.
    async fn choose_host(&self, want: Placing) -> SeamResult<Placed>;
    /// How many machines could take an instance at all. A deployment with
    /// one skips placement, so a create needs no health poll.
    async fn placeable_hosts(&self) -> SeamResult<usize>;
    /// The slot division of the deployment.
    async fn deployment(&self) -> SeamResult<Deployment>;
    /// Every runner slot and who owns it.
    async fn slots(&self) -> SeamResult<Vec<Slot>>;
    async fn user_by_id(&self, id: UserId) -> SeamResult<User>;
    /// Changes the row name and releases the old one atomically.
    async fn rename_instance(
        &self,
        uuid: InstanceId,
        new_name: &str,
        cooldown: Duration,
    ) -> SeamResult<()>;
    /// Runs the capacity check of [`Store::resize`] and writes nothing. A
    /// grown disk cannot shrink again, so the check comes first.
    async fn check_resize(
        &self,
        uuid: InstanceId,
        memory_mib: u64,
        disk_gib: u64,
        capacity: Capacity,
    ) -> SeamResult<()>;
    /// Reruns the capacity check with this instance's current figures
    /// excluded from the host sums, then writes the new figures.
    async fn resize(
        &self,
        uuid: InstanceId,
        vcpu: u32,
        memory_mib: u64,
        disk_gib: u64,
        nested: bool,
        capacity: Capacity,
    ) -> SeamResult<()>;
    async fn set_desired_state(&self, uuid: InstanceId, state: DesiredState) -> SeamResult<()>;
    /// Records an observed state. `stopped` also makes the hardware state
    /// current, here and in [`Store::update_observed_states`].
    async fn set_observed_state(&self, uuid: InstanceId, state: State) -> SeamResult<()>;
    async fn set_hardware_state(&self, uuid: InstanceId, hardware: HardwareState)
    -> SeamResult<()>;
    async fn update_observed_states(&self, states: HashMap<InstanceId, State>) -> SeamResult<()>;
}

/// The answer of placement.
#[derive(Debug, Clone)]
pub struct Placed {
    pub host_id: HostId,
    pub version: ImageVersion,
}

/// The machines an instance can live on.
///
/// The identity, the address, the MAC, and the image version are
/// deployment-wide and the controller decides them. Only the
/// disk, the seed image, and the domain belong to one machine, and this
/// trait reaches them.
#[async_trait]
pub trait Fleet: Send + Sync {
    /// Makes the overlay and the seed image, defines the domain, and starts
    /// it when asked. Returns the state it observed afterwards. An
    /// implementation removes its own partial work before it returns an
    /// error: the caller cannot remove files on another machine.
    async fn provision(&self, spec: &ProvisionSpec) -> SeamResult<State>;
    /// Builds an instance from the disk of a stopped one, on the machine
    /// that holds both. As with [`Fleet::provision`], an implementation
    /// removes its own partial work before it returns an error, and it never
    /// changes the source. The controller copies its own disks itself.
    async fn copy(&self, spec: &CopySpec) -> SeamResult<State>;
    /// Removes whatever another machine has of an instance that failed to
    /// build there. It waits for a build that still runs on that machine.
    /// `Ok` means that the machine confirmed that nothing is left.
    async fn discard(&self, instance: &Instance) -> SeamResult<()>;
    /// Removes the domain, the overlay, and the seed image.
    async fn deprovision(&self, host_id: HostId, instance: &Instance) -> SeamResult<()>;
    /// The hypervisor of one machine, or `None` when it cannot be reached.
    /// Actions on the domain go through it, because the domain is there.
    async fn hypervisor(&self, host_id: HostId) -> Option<Arc<dyn Hypervisor>>;
    /// Defines an existing instance again on the machine that runs it and
    /// keeps its overlay and seed image. A rename or a resize on another
    /// machine goes here, never through [`Fleet::hypervisor`] `remove`,
    /// which also deletes the disk there. Returns the state the
    /// machine observed afterwards.
    async fn redefine(&self, spec: &RedefineSpec) -> SeamResult<State>;
    /// Grows the overlay of an instance on the machine that holds it. The
    /// controller never runs `qemu-img` for another machine's disk.
    async fn resize_disk(
        &self,
        host_id: HostId,
        instance: &Instance,
        disk_gib: u64,
    ) -> SeamResult<()>;
}

/// What one machine needs to define one existing instance again.
#[derive(Debug, Clone)]
pub struct RedefineSpec {
    pub host_id: HostId,
    /// The instance with the name and size it is to have.
    pub instance: Instance,
    /// The libvirt network of the owner.
    pub network: String,
    /// The domain name libvirt has now, when a rename changes it.
    pub previous_name: Option<String>,
}

/// What one machine needs to build one instance.
#[derive(Debug, Clone)]
pub struct ProvisionSpec {
    pub host_id: HostId,
    pub instance: Instance,
    /// The libvirt network of the owner.
    pub network: String,
    /// What cloud-init writes into the guest on first boot.
    pub seed: Seed,
    /// Whether the domain starts once it is defined.
    pub start: bool,
}

/// What one machine needs to build one instance from another one's disk.
#[derive(Debug, Clone)]
pub struct CopySpec {
    pub provision: ProvisionSpec,
    /// The instance to copy, on the same machine.
    pub source: Instance,
}

/// Builds the NoCloud seed ISO.
#[async_trait]
pub trait IsoBuilder: Send + Sync {
    async fn build(&self, seed: &Seed, iso_path: &Path) -> SeamResult<()>;
}

#[async_trait]
impl IsoBuilder for bento_cloudinit::Builder {
    async fn build(&self, seed: &Seed, iso_path: &Path) -> SeamResult<()> {
        Ok(self.build(seed, iso_path).await?)
    }
}

/// Grows an existing overlay.
#[async_trait]
pub trait OverlayResizer: Send + Sync {
    async fn resize_overlay(&self, overlay_path: &Path, disk_gib: u64) -> SeamResult<()>;
}

/// Reads whether the host's KVM module allows nested virtualization.
pub trait NestedProbe: Send + Sync {
    fn state(&self) -> NestedState;
}

/// Reads the kernel parameters of this host.
#[derive(Debug, Clone, Copy, Default)]
pub struct HostNested;

impl NestedProbe for HostNested {
    fn state(&self) -> NestedState {
        bento_hypervisor::host_nested_state()
    }
}

/// A probe with a fixed answer, for tests.
#[derive(Debug, Clone)]
pub struct FixedNested(pub NestedState);

impl NestedProbe for FixedNested {
    fn state(&self) -> NestedState {
        self.0.clone()
    }
}
