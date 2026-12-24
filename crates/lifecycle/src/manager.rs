use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use bento_hypervisor::{AutostartClearer, Definer, DomainSpec, Hypervisor};
use bento_network::{AddressStore, Ipv4Prefix, Plan, Slots, UserNetwork};
use bento_types::{HostId, Instance, InstanceId, SlotNumber, User};

use crate::first_boot::SeedTracker;
use crate::locks::InstanceGuard;
use crate::seams::{HostNested, IsoBuilder, NestedProbe, OverlayResizer};
use crate::{Error, Fleet, QemuImgResizer, Result, Store};

/// How often the manager checks the hypervisor for drift.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(30);
/// How often a restore start waits and looks again.
const DEFAULT_START_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How long a restore start waits for the guest.
const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Wires a [`Manager`]. [`Config::new`] takes the parts that have no
/// default; the rest start at the documented values, so override them with
/// struct update syntax. A zero `name_cooldown` is no cooldown.
/// A zero batch size, interval, or timeout, and an empty resolver list, are
/// refused.
pub struct Config {
    pub hypervisor: Arc<dyn Hypervisor>,
    /// Replaces a persistent definition. Absent on a hypervisor that cannot.
    pub definer: Option<Arc<dyn Definer>>,
    /// Clears the libvirt autostart flag. Absent on a hypervisor that cannot.
    pub autostart_clearer: Option<Arc<dyn AutostartClearer>>,
    pub store: Arc<dyn Store>,
    /// The machine this manager runs on. It selects rows for host-local
    /// work.
    pub host_id: HostId,
    /// The machines an instance can live on.
    pub fleet: Arc<dyn Fleet>,
    pub iso: Arc<dyn IsoBuilder>,
    pub resizer: Arc<dyn OverlayResizer>,
    pub nested: Arc<dyn NestedProbe>,
    pub plan: Plan,
    pub storage_dir: PathBuf,
    pub name_cooldown: Duration,
    /// The most vCPUs one instance may have.
    pub max_vcpu: u32,
    pub batch_size: usize,
    pub dns: Vec<IpAddr>,
    pub poll_interval: Duration,
    pub start_poll_interval: Duration,
    pub start_timeout: Duration,
}

impl Config {
    pub fn new(
        hypervisor: Arc<dyn Hypervisor>,
        store: Arc<dyn Store>,
        fleet: Arc<dyn Fleet>,
        iso: Arc<dyn IsoBuilder>,
        plan: Plan,
        storage_dir: PathBuf,
    ) -> Self {
        Self {
            hypervisor,
            definer: None,
            autostart_clearer: None,
            store,
            host_id: HostId(0),
            fleet,
            iso,
            resizer: Arc::new(QemuImgResizer::default()),
            nested: Arc::new(HostNested),
            plan,
            storage_dir,
            name_cooldown: bento_config::defaults::NAME_COOLDOWN,
            max_vcpu: bento_config::defaults::MAX_VCPU,
            batch_size: bento_config::defaults::RESTORE_BATCH_SIZE as usize,
            dns: bento_network::DEFAULT_DNS.to_vec(),
            poll_interval: DEFAULT_POLL_INTERVAL,
            start_poll_interval: DEFAULT_START_POLL_INTERVAL,
            start_timeout: DEFAULT_START_TIMEOUT,
        }
    }
}

/// Orchestrates instance lifecycle operations.
pub struct Manager {
    pub(crate) hyp: Arc<dyn Hypervisor>,
    pub(crate) definer: Option<Arc<dyn Definer>>,
    pub(crate) autostart_clearer: Option<Arc<dyn AutostartClearer>>,
    pub(crate) store: Arc<dyn Store>,
    pub(crate) host_id: HostId,
    pub(crate) fleet: Arc<dyn Fleet>,
    pub(crate) iso: Arc<dyn IsoBuilder>,
    pub(crate) resizer: Arc<dyn OverlayResizer>,
    pub(crate) nested: Arc<dyn NestedProbe>,
    pub(crate) plan: Plan,
    pub(crate) storage_dir: PathBuf,
    pub(crate) cooldown: Duration,
    pub(crate) max_vcpu: u32,
    pub(crate) batch_size: usize,
    pub(crate) dns: Vec<IpAddr>,
    pub(crate) poll_every: Duration,
    pub(crate) start_poll: Duration,
    pub(crate) start_wait: Duration,
    /// One lock per instance UUID. An action that checks a fact and then
    /// acts on it holds the lock across both, so actions on one instance
    /// never interleave. An [`InstanceGuard`] adds the lock file
    /// that covers the other processes.
    locks: Mutex<HashMap<InstanceId, Arc<tokio::sync::Mutex<()>>>>,
    /// Machines with a restore running now, with the number of calls. The
    /// poll and a runner's observer read it through
    /// [`Manager::is_restoring`] and leave a `starting` row alone.
    pub(crate) restoring: Mutex<HashMap<HostId, usize>>,
    /// The first-boot seed cleanup state of this machine's instances.
    pub(crate) settle: Mutex<SeedTracker>,
}

/// Locks a mutex whose guarded data stays valid when a holder panics.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Manager {
    pub fn new(config: Config) -> Result<Self> {
        if config.storage_dir.as_os_str().is_empty() {
            return Err(Error::Config("a storage directory"));
        }
        if config.max_vcpu == 0 {
            return Err(Error::Config("a vCPU limit of at least 1"));
        }
        if config.batch_size == 0 {
            return Err(Error::Config("a batch size of at least 1"));
        }
        if config.dns.is_empty() {
            return Err(Error::Config("at least one DNS resolver"));
        }
        if config.poll_interval.is_zero()
            || config.start_poll_interval.is_zero()
            || config.start_timeout.is_zero()
        {
            return Err(Error::Config("poll and start intervals above zero"));
        }
        Ok(Self {
            hyp: config.hypervisor,
            definer: config.definer,
            autostart_clearer: config.autostart_clearer,
            store: config.store,
            host_id: config.host_id,
            fleet: config.fleet,
            iso: config.iso,
            resizer: config.resizer,
            nested: config.nested,
            plan: config.plan,
            storage_dir: config.storage_dir,
            cooldown: config.name_cooldown,
            max_vcpu: config.max_vcpu,
            batch_size: config.batch_size,
            dns: config.dns,
            poll_every: config.poll_interval,
            start_poll: config.start_poll_interval,
            start_wait: config.start_timeout,
            locks: Mutex::default(),
            restoring: Mutex::default(),
            settle: Mutex::default(),
        })
    }

    /// Refuses a vCPU count above the configured limit.
    pub(crate) fn check_vcpu(&self, vcpu: u32) -> Result<()> {
        if vcpu > self.max_vcpu {
            return Err(Error::TooManyVcpu {
                requested: vcpu,
                limit: self.max_vcpu,
            });
        }
        Ok(())
    }

    fn lock_for(&self, uuid: InstanceId) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.locks).entry(uuid).or_default().clone()
    }

    /// Waits for the action lock of one instance. Hold the guard from the
    /// first read of the row to the last write, and read the row again after
    /// taking it. A holder must not take the lock again for the same UUID.
    ///
    /// It holds against every process that uses this storage directory:
    /// `sshd` starts instances that `serve` may be copying.
    pub(crate) async fn lock_instance(&self, uuid: InstanceId) -> Result<InstanceGuard> {
        let process = self.lock_for(uuid).lock_owned().await;
        InstanceGuard::wait(process, &self.lock_path(uuid))
            .await
            .map_err(Error::Lock)
    }

    /// Takes the lock only when no action holds it, so that one slow action
    /// cannot stall a background sweep of every other instance. A lock file
    /// that cannot be used counts as held.
    pub(crate) fn try_lock_instance(&self, uuid: InstanceId) -> Option<InstanceGuard> {
        let process = self.lock_for(uuid).try_lock_owned().ok()?;
        InstanceGuard::attempt(process, &self.lock_path(uuid)).unwrap_or_else(|error| {
            tracing::warn!(%uuid, %error, "instance not locked; skipped");
            None
        })
    }

    fn lock_path(&self, uuid: InstanceId) -> PathBuf {
        self.storage_dir.join(format!("{uuid}.lock"))
    }

    /// Drops the lock and the first-boot entry of an instance whose row is
    /// gone. A holder keeps its own handle, so this is safe under the guard.
    pub(crate) fn forget(&self, uuid: InstanceId) {
        lock(&self.locks).remove(&uuid);
        lock(&self.settle).forget(uuid);
    }

    /// Takes the action lock, then reads the row, so that no check works on
    /// a snapshot another action has changed.
    pub(crate) async fn locked_instance(
        &self,
        uuid: InstanceId,
    ) -> Result<(InstanceGuard, Instance)> {
        let guard = self.lock_instance(uuid).await?;
        let instance = self.store.instance(uuid).await.map_err(Error::Store)?;
        Ok((guard, instance))
    }

    /// The hypervisor of one machine: the local one, or the one a runner
    /// reaches.
    pub(crate) async fn hyp_of_host(&self, host_id: HostId) -> Result<Arc<dyn Hypervisor>> {
        if host_id == self.host_id {
            return Ok(Arc::clone(&self.hyp));
        }
        self.fleet
            .hypervisor(host_id)
            .await
            .ok_or(Error::HostUnreachable { host_id })
    }

    /// The hypervisor that can act on one instance's domain.
    pub(crate) async fn hyp_for(&self, instance: &Instance) -> Result<Arc<dyn Hypervisor>> {
        self.hyp_of_host(instance.host_id).await
    }

    /// Root volume path. It derives from the UUID, so a rename never moves
    /// a disk.
    pub fn overlay_path(&self, uuid: InstanceId) -> PathBuf {
        self.storage_dir.join(format!("{uuid}.qcow2"))
    }

    /// Seed path, present only until the first successful boot.
    pub fn seed_iso_path(&self, uuid: InstanceId) -> PathBuf {
        self.storage_dir.join(format!("{uuid}-seed.iso"))
    }

    pub(crate) fn check_nested(&self) -> Result<()> {
        let state = self.nested.state();
        if state.is_enabled() {
            return Ok(());
        }
        let mut message =
            "load the KVM module with kvm_intel.nested=1 (Intel) or kvm_amd.nested=1 (AMD)"
                .to_string();
        if let Some(path) = state.path() {
            message.push_str(": ");
            message.push_str(&path.display().to_string());
        }
        Err(Error::NestedUnavailable(message))
    }

    /// The libvirt network of an owner, by the deterministic name every
    /// machine derives from the subnet index.
    pub(crate) fn user_network_name(&self, owner: &User) -> Result<String> {
        let index = self.plan.index(owner.subnet)?;
        Ok(UserNetwork::new(self.plan, index)?.name)
    }

    pub(crate) fn domain_xml(
        &self,
        instance: &Instance,
        owner: &User,
        with_iso: bool,
    ) -> Result<String> {
        bento_hypervisor::domain_xml(&DomainSpec {
            name: instance.name.clone(),
            uuid: instance.uuid,
            vcpu: instance.vcpu,
            memory_mib: instance.memory_mib,
            disk_path: self.overlay_path(instance.uuid).display().to_string(),
            iso_path: with_iso.then(|| self.seed_iso_path(instance.uuid).display().to_string()),
            network: self.user_network_name(owner)?,
            mac: instance.mac,
            nested: instance.nested,
            ksm: instance.ksm,
            arch: instance.arch,
        })
        .map_err(|source| Error::HypervisorHost {
            action: "render the domain XML",
            source,
        })
    }

    pub(crate) async fn domain_xml_for(
        &self,
        instance: &Instance,
        with_iso: bool,
    ) -> Result<String> {
        let owner = self
            .store
            .user_by_id(instance.owner_id)
            .await
            .map_err(Error::Store)?;
        self.domain_xml(instance, &owner, with_iso)
    }
}

struct AddressView(Arc<dyn Store>);

#[async_trait]
impl AddressStore for AddressView {
    async fn used_addresses(
        &self,
        subnet: Ipv4Prefix,
    ) -> std::result::Result<Vec<Ipv4Addr>, bento_network::DynError> {
        let rows = self.0.instances().await?;
        Ok(rows
            .into_iter()
            .map(|instance| instance.address)
            .filter(|address| subnet.contains(*address))
            .collect())
    }
}

/// Picks the address and slot for a new instance on one machine.
///
/// Slot ownership is deployment-wide, so the address alone says which
/// machine runs the instance. A machine may own several slots;
/// the lowest-numbered one with a free address wins, so addresses pack
/// densely. A machine with no active slot has no range to allocate from
/// ([`Error::NoSlotForHost`]).
pub(crate) async fn allocate_in_owned_slot(
    store: &Arc<dyn Store>,
    host_id: HostId,
    subnet: Ipv4Prefix,
) -> Result<(Ipv4Addr, SlotNumber)> {
    let deployment = store.deployment().await.map_err(Error::Store)?;
    let slots = Slots::new(deployment.runner_prefix)?;
    let mut owned: Vec<SlotNumber> = store
        .slots()
        .await
        .map_err(Error::Store)?
        .into_iter()
        .filter(|slot| slot.owner_host_id == host_id && slot.state.is_active())
        .map(|slot| slot.number)
        .collect();
    owned.sort_unstable();
    if owned.is_empty() {
        return Err(Error::NoSlotForHost { host_id });
    }

    let view = AddressView(store.clone());
    for slot in owned {
        match bento_network::allocate_address(&view, subnet, slots, slot).await {
            Ok(address) => return Ok((address, slot)),
            Err(bento_network::Error::AddressesExhausted) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(bento_network::Error::AddressesExhausted.into())
}
