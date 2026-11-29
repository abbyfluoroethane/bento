use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bento_cloudinit::Seed;
use bento_hypervisor::{AutostartClearer, Definer, DomainSpec, Hypervisor};
use bento_network::{AddressStore, Ipv4Prefix, Plan, Slots, UserNetwork};
use bento_types::{
    Capacity, Deployment, DesiredState, Image, ImageVersion, Instance, Placing, Slot, SlotState,
    State, User,
};
use time::OffsetDateTime;
use tokio::sync::OwnedMutexGuard;

use crate::{Error, QemuImgResizer};

/// A thread-safe dynamic error returned through a consumer-side seam.
pub type DynError = Box<dyn std::error::Error + Send + Sync + 'static>;
/// The lifecycle result type.
pub type Result<T> = std::result::Result<T, Error>;

/// The consumer-side view of the data layer that lifecycle needs.
#[async_trait]
pub trait Store: Send + Sync {
    /// Runs the name cooldown, the host capacity check, and the insert in
    /// one transaction (SPEC sections 6.1 and 7.2).
    async fn create_instance(
        &self,
        instance: Instance,
        cooldown: Duration,
        capacity: Capacity,
    ) -> std::result::Result<(), DynError>;
    /// Deletes the row, cascades shares, and releases the name in one
    /// transaction (SPEC 11.1 steps 3 and 4).
    async fn delete_instance(&self, uuid: &str) -> std::result::Result<Instance, DynError>;
    async fn instance(&self, uuid: &str) -> std::result::Result<Instance, DynError>;
    async fn instances(&self) -> std::result::Result<Vec<Instance>, DynError>;
    /// Lists one host's instances for host-local checks (MULTI-NODE 21).
    async fn instances_on_host(&self, host_id: i64)
    -> std::result::Result<Vec<Instance>, DynError>;
    /// Lists one host's desired-running, observed-stopped instances. Restore
    /// must not act on another host's instances (SPEC 11.2, MULTI-NODE 21).
    async fn instances_to_restore(
        &self,
        host_id: i64,
    ) -> std::result::Result<Vec<Instance>, DynError>;
    /// Ends the `provisioning` state of a row that a create or a copy
    /// built, and records the state libvirt shows. It changes a row only
    /// while it is `provisioning`, and says whether it did (SPEC 11.2).
    async fn finish_provisioning(
        &self,
        uuid: &str,
        observed: State,
    ) -> std::result::Result<bool, DynError>;
    /// Lists the rows of one host that are still `provisioning`: a create
    /// that is running now, or one that a crash cut short (SPEC 11.2).
    async fn provisioning_instances(
        &self,
        host_id: i64,
    ) -> std::result::Result<Vec<Instance>, DynError>;
    async fn image(&self, name: &str) -> std::result::Result<Image, DynError>;
    async fn image_version(&self, checksum: &str) -> std::result::Result<ImageVersion, DynError>;
    /// Lists active machines that do not hold the image version used by a
    /// new instance (MULTI-NODE 13.2).
    async fn hosts_missing_image(
        &self,
        image_name: &str,
        checksum: &str,
    ) -> std::result::Result<Vec<String>, DynError>;
    /// The ceiling of one machine (SPEC 6.1, MULTI-NODE 12).
    ///
    /// Capacity belongs to a host. A deployment with two machines has two
    /// ceilings, and an instance is weighed against the ceiling of the
    /// machine it will run on, never against the controller's.
    async fn host_capacity(&self, host_id: i64) -> std::result::Result<Capacity, DynError>;
    /// Chooses the machine for a new instance (MULTI-NODE 12).
    ///
    /// It returns the id of the machine and refuses when no machine can
    /// take the instance, naming each one it rejected and why.
    async fn choose_host(&self, want: Placing) -> std::result::Result<i64, DynError>;
    /// How many machines could take an instance at all.
    ///
    /// A deployment with one machine skips placement and keeps using it,
    /// which is what version 1 did. Asking a placement question of a
    /// deployment that has only one answer would make a create depend on
    /// a health poll that a single-machine deployment need not run.
    async fn placeable_hosts(&self) -> std::result::Result<usize, DynError>;
    /// The deployment slot division (MULTI-NODE 7.1). A `/24` is one
    /// slot, which is what a single-machine deployment has.
    async fn deployment(&self) -> std::result::Result<Deployment, DynError>;
    /// Every runner slot and who owns it (MULTI-NODE 7.2).
    async fn slots(&self) -> std::result::Result<Vec<Slot>, DynError>;
    async fn user_by_id(&self, id: i64) -> std::result::Result<User, DynError>;
    /// Changes the row name and releases the old one atomically (SPEC 7.2).
    async fn rename_instance(
        &self,
        uuid: &str,
        new_name: &str,
        cooldown: Duration,
    ) -> std::result::Result<(), DynError>;
    /// Runs the capacity check of [`Store::resize`] and writes nothing.
    /// The disk grows between the two calls, and a grown disk cannot
    /// shrink again, so the check comes first (SPEC 11.1).
    async fn check_resize(
        &self,
        uuid: &str,
        memory_mib: u64,
        disk_gib: u64,
        capacity: Capacity,
    ) -> std::result::Result<(), DynError>;
    /// Reruns the capacity check with this instance's current figures
    /// excluded from the host sums.
    async fn resize(
        &self,
        uuid: &str,
        vcpu: u32,
        memory_mib: u64,
        disk_gib: u64,
        nested: bool,
        capacity: Capacity,
    ) -> std::result::Result<(), DynError>;
    async fn set_desired_state(
        &self,
        uuid: &str,
        state: DesiredState,
    ) -> std::result::Result<(), DynError>;
    async fn set_observed_state(
        &self,
        uuid: &str,
        state: State,
    ) -> std::result::Result<(), DynError>;
    async fn update_observed_states(
        &self,
        states: HashMap<String, State>,
    ) -> std::result::Result<(), DynError>;
}

/// The machines an instance can live on (MULTI-NODE 13.1).
///
/// This is the seam that lets an instance live on a machine other than
/// the controller's. Everything above it is the same work whichever
/// machine that is: the identity, the address, the MAC, and the image
/// version are deployment-wide decisions and the controller makes them
/// all (SPEC 6.2). Only the disk, the seed image, and the domain belong
/// to one machine, and they are what this trait reaches.
#[async_trait]
pub trait Fleet: Send + Sync {
    /// Makes the overlay and the seed image, defines the domain, and
    /// starts it when asked. Returns the state it observed afterwards.
    ///
    /// An implementation cleans up its own partial work before it
    /// returns an error. The caller removes the database row; it cannot
    /// remove files on another machine.
    async fn provision(&self, spec: &ProvisionSpec) -> std::result::Result<State, DynError>;
    /// Removes the domain, the overlay, and the seed image.
    async fn deprovision(
        &self,
        host_id: i64,
        instance: &Instance,
    ) -> std::result::Result<(), DynError>;
    /// The hypervisor of one machine.
    ///
    /// Starting, stopping, rebooting, renaming, and removing an instance
    /// all act on the domain, and the domain is on the machine that runs
    /// it. Reaching that machine is the only thing those operations need
    /// to know about the fleet.
    ///
    /// `None` means the machine cannot be reached, which is what a
    /// deployment with no runner endpoints answers for any machine but
    /// its own.
    async fn hypervisor(&self, host_id: i64) -> Option<Arc<dyn Hypervisor>>;
    /// Defines an existing instance again on the machine that runs it,
    /// and keeps its overlay and seed image (MULTI-NODE 11.5).
    ///
    /// A rename and a resize of an instance on another machine go here.
    /// They must never undefine through [`Fleet::hypervisor`]: on another
    /// machine that `remove` also deletes the disk. Returns the state the
    /// machine observed afterwards.
    async fn redefine(&self, spec: &RedefineSpec) -> std::result::Result<State, DynError>;
    /// Grows the overlay of an instance on the machine that runs it
    /// (MULTI-NODE 11.5). The overlay is a file on that machine, so the
    /// controller must not run `qemu-img` for it.
    async fn resize_disk(
        &self,
        host_id: i64,
        instance: &Instance,
        disk_gib: u64,
    ) -> std::result::Result<(), DynError>;
}

/// What one machine needs to define one existing instance again.
#[derive(Debug, Clone)]
pub struct RedefineSpec {
    /// The machine that runs it.
    pub host_id: i64,
    /// The instance with the name and size it is to have.
    pub instance: Instance,
    /// The libvirt network of the owner (SPEC 6.2).
    pub network: String,
    /// The domain name libvirt has now, when a rename changes it.
    pub previous_name: Option<String>,
}

/// What one machine needs to build one instance.
#[derive(Debug, Clone)]
pub struct ProvisionSpec {
    /// The machine that will run it.
    pub host_id: i64,
    pub instance: Instance,
    /// The libvirt network of the owner (SPEC 6.2).
    pub network: String,
    /// What cloud-init writes into the guest on first boot.
    pub seed: Seed,
    /// A bootc image bakes its packages in and takes no seed drive.
    pub with_seed_iso: bool,
    /// Whether the domain starts once it is defined.
    pub start: bool,
}

/// Builds the NoCloud seed ISO (SPEC 5.2).
#[async_trait]
pub trait IsoBuilder: Send + Sync {
    async fn build(&self, seed: &Seed, iso_path: &Path) -> std::result::Result<(), DynError>;
}

#[async_trait]
impl IsoBuilder for bento_cloudinit::Builder {
    async fn build(&self, seed: &Seed, iso_path: &Path) -> std::result::Result<(), DynError> {
        self.build(seed, iso_path)
            .await
            .map_err(|error| Box::new(error) as DynError)
    }
}

/// Grows an existing overlay.
#[async_trait]
pub trait OverlayResizer: Send + Sync {
    async fn resize_overlay(
        &self,
        overlay_path: &Path,
        disk_gib: u64,
    ) -> std::result::Result<(), DynError>;
}

/// Injectable asynchronous wait primitive.
#[async_trait]
pub trait Sleep: Send + Sync {
    async fn sleep(&self, duration: Duration);
}

/// Injectable progress/warning sink.
pub trait LifecycleLogger: Send + Sync {
    fn info(&self, message: &str);
    fn warn(&self, message: &str);
    fn error(&self, message: &str);
}

#[derive(Debug)]
struct TokioSleep;

#[async_trait]
impl Sleep for TokioSleep {
    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

#[derive(Debug)]
struct TracingLogger;

impl LifecycleLogger for TracingLogger {
    fn info(&self, message: &str) {
        tracing::info!("{message}");
    }
    fn warn(&self, message: &str) {
        tracing::warn!("{message}");
    }
    fn error(&self, message: &str) {
        tracing::error!("{message}");
    }
}

pub type NestedProbe = Arc<dyn Fn() -> (bool, String) + Send + Sync>;
pub type UuidMint = Arc<dyn Fn() -> String + Send + Sync>;
pub type Clock = Arc<dyn Fn() -> OffsetDateTime + Send + Sync>;
pub type DeleteIsoFuture = Pin<Box<dyn Future<Output = std::result::Result<(), DynError>> + Send>>;
pub type DeleteIso = Arc<dyn Fn(PathBuf) -> DeleteIsoFuture + Send + Sync>;
pub type IsoExists = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// Wires a [`Manager`]. The hypervisor, store, fleet, ISO builder, network
/// plan, and storage directory are required, so [`Config::new`] takes
/// them and a `Config` cannot exist without them. The tunable values
/// start at the documented defaults; `Manager::new` takes the values it is
/// given as they are. A zero `name_cooldown` is no cooldown (SPEC 7.2). A
/// zero batch size, interval, or timeout, and an empty resolver list, are
/// refused.
pub struct Config {
    pub hypervisor: Arc<dyn Hypervisor>,
    /// Optional persistent XML replacement capability.
    pub definer: Option<Arc<dyn Definer>>,
    /// Optional libvirt autostart clearing capability.
    pub autostart_clearer: Option<Arc<dyn AutostartClearer>>,
    pub store: Arc<dyn Store>,
    /// Selects rows for host-local work (MULTI-NODE 21).
    pub host_id: i64,
    /// The machines an instance can live on. `bentod` supplies one that
    /// acts locally or calls a runner, whichever machine an instance is
    /// on (MULTI-NODE 13.1).
    pub fleet: Arc<dyn Fleet>,
    pub iso: Arc<dyn IsoBuilder>,
    pub resizer: Option<Arc<dyn OverlayResizer>>,
    pub plan: Plan,
    pub storage_dir: PathBuf,
    pub name_cooldown: Duration,
    pub batch_size: usize,
    pub dns: Vec<IpAddr>,
    pub logger: Option<Arc<dyn LifecycleLogger>>,
    pub nested_enabled: Option<NestedProbe>,
    pub poll_interval: Duration,
    pub start_poll_interval: Duration,
    pub start_timeout: Duration,
    pub sleep: Option<Arc<dyn Sleep>>,
    pub new_uuid: Option<UuidMint>,
    pub now: Option<Clock>,
    pub delete_iso: Option<DeleteIso>,
    pub iso_exists: Option<IsoExists>,
}

impl Config {
    /// A configuration with the required parts and the documented defaults
    /// for the rest. Set the other fields with struct update syntax.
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
            host_id: 0,
            fleet,
            iso,
            resizer: None,
            plan,
            storage_dir,
            name_cooldown: bento_config::defaults::NAME_COOLDOWN,
            batch_size: bento_config::defaults::RESTORE_BATCH_SIZE as usize,
            dns: bento_network::DEFAULT_DNS.to_vec(),
            logger: None,
            nested_enabled: None,
            poll_interval: DEFAULT_POLL_INTERVAL,
            start_poll_interval: DEFAULT_START_POLL_INTERVAL,
            start_timeout: DEFAULT_START_TIMEOUT,
            sleep: None,
            new_uuid: None,
            now: None,
            delete_iso: None,
            iso_exists: None,
        }
    }
}

/// How often the manager checks the hypervisor for drift.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(30);
/// How often a start waits and looks again.
const DEFAULT_START_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How long a start waits for the guest.
const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Orchestrates instance lifecycle operations.
pub struct Manager {
    pub(crate) hyp: Arc<dyn Hypervisor>,
    pub(crate) definer: Option<Arc<dyn Definer>>,
    pub(crate) autostart_clearer: Option<Arc<dyn AutostartClearer>>,
    pub(crate) store: Arc<dyn Store>,
    pub(crate) host_id: i64,
    /// The machines an instance can live on (MULTI-NODE 13.1).
    pub(crate) fleet: Arc<dyn Fleet>,
    pub(crate) iso: Arc<dyn IsoBuilder>,
    pub(crate) resizer: Arc<dyn OverlayResizer>,
    pub(crate) plan: Plan,
    pub(crate) storage_dir: PathBuf,
    pub(crate) cooldown: Duration,
    pub(crate) batch_size: usize,
    pub(crate) dns: Vec<IpAddr>,
    pub(crate) log: Arc<dyn LifecycleLogger>,
    pub(crate) nested: NestedProbe,
    pub(crate) poll_every: Duration,
    pub(crate) start_poll: Duration,
    pub(crate) start_wait: Duration,
    pub(crate) sleep: Arc<dyn Sleep>,
    pub(crate) new_uuid: UuidMint,
    pub(crate) now: Clock,
    pub(crate) delete_iso: DeleteIso,
    pub(crate) iso_exists: IsoExists,
    /// One lock per instance UUID. Every action that checks a fact and then
    /// acts on it holds the lock across both, so a start, a rename, a copy,
    /// a removal, and a create of the same instance cannot interleave
    /// (SPEC 11.1, 12).
    locks: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// True while `restore` runs. The poller then leaves a `starting` row
    /// alone when the domain is still shut off, so the user sees `starting`
    /// (SPEC 11.2). It is false again when restore ends, so nothing stays
    /// stuck.
    pub(crate) restoring: std::sync::atomic::AtomicBool,
    /// Machines that a `restore_host` is working on now, with the number
    /// of calls. The observer of a runner reads it through
    /// [`Manager::is_restoring`], so that it does not write `stopped` over
    /// a `starting` row (SPEC 11.2, MULTI-NODE 14.3).
    pub(crate) restoring_hosts: std::sync::Mutex<HashMap<i64, usize>>,
    /// When each instance that still has a seed ISO was first seen
    /// `running` in an unbroken run of polls (SPEC 5.2). It lives in
    /// memory only: a restart of bentod loses it and the time starts
    /// again, which only delays the cleanup.
    pub(crate) first_running: std::sync::Mutex<HashMap<String, OffsetDateTime>>,
}

impl Manager {
    /// Validates configuration and applies injectable defaults.
    pub fn new(config: Config) -> Result<Self> {
        if config.storage_dir.as_os_str().is_empty() {
            return Err(Error::Config("a StorageDir"));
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
        let nested = config.nested_enabled.unwrap_or_else(|| {
            Arc::new(|| {
                let state = bento_hypervisor::nested_enabled(
                    bento_hypervisor::CheckConfig::default(),
                    &bento_hypervisor::default_check_deps(),
                );
                (
                    state.is_enabled(),
                    state
                        .path()
                        .map_or_else(String::new, |path| path.display().to_string()),
                )
            })
        });
        let delete_iso = config.delete_iso.unwrap_or_else(|| {
            Arc::new(|path| {
                Box::pin(async move {
                    bento_cloudinit::delete(path).map_err(|error| Box::new(error) as DynError)
                })
            })
        });
        let iso_exists = config.iso_exists.unwrap_or_else(|| Arc::new(Path::exists));
        Ok(Self {
            hyp: config.hypervisor,
            definer: config.definer,
            autostart_clearer: config.autostart_clearer,
            store: config.store,
            host_id: config.host_id,
            fleet: config.fleet,
            iso: config.iso,
            resizer: config
                .resizer
                .unwrap_or_else(|| Arc::new(QemuImgResizer::default())),
            plan: config.plan,
            storage_dir: config.storage_dir,
            cooldown: config.name_cooldown,
            batch_size: config.batch_size,
            dns: config.dns,
            log: config.logger.unwrap_or_else(|| Arc::new(TracingLogger)),
            nested,
            poll_every: config.poll_interval,
            start_poll: config.start_poll_interval,
            start_wait: config.start_timeout,
            sleep: config.sleep.unwrap_or_else(|| Arc::new(TokioSleep)),
            new_uuid: config.new_uuid.unwrap_or_else(|| Arc::new(random_uuid)),
            now: config
                .now
                .unwrap_or_else(|| Arc::new(OffsetDateTime::now_utc)),
            delete_iso,
            iso_exists,
            locks: std::sync::Mutex::default(),
            restoring: std::sync::atomic::AtomicBool::new(false),
            restoring_hosts: std::sync::Mutex::default(),
            first_running: std::sync::Mutex::default(),
        })
    }

    fn lock_for(&self, uuid: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(uuid.to_owned())
            .or_default()
            .clone()
    }

    /// Waits for the action lock of one instance. The guard must be held
    /// from the first read of the row to the last write, and the row must
    /// be read again after the guard is taken. A method that holds it must
    /// not call another method that takes it for the same UUID.
    pub(crate) async fn lock_instance(&self, uuid: &str) -> OwnedMutexGuard<()> {
        self.lock_for(uuid).lock_owned().await
    }

    /// Takes the lock only when no action holds it. A background sweep uses
    /// this so that one slow action cannot stall the sweep of every other
    /// instance.
    pub(crate) fn try_lock_instance(&self, uuid: &str) -> Option<OwnedMutexGuard<()>> {
        self.lock_for(uuid).try_lock_owned().ok()
    }

    /// Drops the lock entry of an instance whose row is gone. A holder that
    /// still has the guard keeps its own handle, so this is safe to call
    /// while the guard is held.
    pub(crate) fn forget_lock(&self, uuid: &str) {
        self.locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(uuid);
        // The first-boot time of a removed instance goes with it.
        self.first_running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(uuid);
    }

    /// Takes the action lock, then reads the row. The row is read after
    /// the lock so that no check works on a snapshot another action has
    /// already changed.
    pub(crate) async fn locked_instance(
        &self,
        uuid: &str,
    ) -> Result<(OwnedMutexGuard<()>, Instance)> {
        let guard = self.lock_instance(uuid).await;
        let instance = self
            .store
            .instance(uuid)
            .await
            .map_err(crate::actions::external)?;
        Ok((guard, instance))
    }

    /// Root volume path. It derives from UUID so rename never moves a disk.
    /// The hypervisor that can act on one instance's domain.
    ///
    /// An instance on this machine uses the local connection. One on
    /// another machine is reached through that machine's runner, because
    /// the domain is there and nowhere else (MULTI-NODE 13.1).
    pub(crate) async fn hyp_for(&self, instance: &Instance) -> Result<Arc<dyn Hypervisor>> {
        if instance.host_id == self.host_id {
            return Ok(Arc::clone(&self.hyp));
        }
        self.fleet
            .hypervisor(instance.host_id)
            .await
            .ok_or_else(|| {
                Error::operation(format!(
                    "lifecycle: {} runs on another machine that cannot be reached",
                    instance.name
                ))
            })
    }

    pub fn overlay_path(&self, uuid: &str) -> PathBuf {
        self.storage_dir.join(format!("{uuid}.qcow2"))
    }

    /// Seed path, present only until the first successful boot (SPEC 5.2).
    pub fn seed_iso_path(&self, uuid: &str) -> PathBuf {
        self.storage_dir.join(format!("{uuid}-seed.iso"))
    }

    pub(crate) fn check_nested(&self) -> Result<()> {
        let (enabled, detail) = (self.nested)();
        if enabled {
            return Ok(());
        }
        let mut message =
            "load the KVM module with kvm_intel.nested=1 (Intel) or kvm_amd.nested=1 (AMD)"
                .to_string();
        if !detail.is_empty() {
            message.push_str(": ");
            message.push_str(&detail);
        }
        Err(Error::NestedUnavailable(message))
    }

    pub(crate) fn domain_xml(
        &self,
        instance: &Instance,
        owner: &User,
        with_iso: bool,
    ) -> Result<String> {
        let subnet = owner.subnet.parse::<Ipv4Prefix>().map_err(|error| {
            Error::operation(format!(
                "lifecycle: user {} has a bad subnet {:?}: {error}",
                owner.name, owner.subnet
            ))
        })?;
        let index = self.plan.index(subnet).map_err(|error| {
            Error::operation(format!(
                "lifecycle: subnet {}/{} outside the private range: {error}",
                subnet.addr,
                subnet.bits,
                error = bento_types::error_chain(&error)
            ))
        })?;
        let network = UserNetwork::new(self.plan, index as isize).map_err(Error::caused)?;
        let arch = bento_types::Arch::host()
            .ok_or_else(|| Error::operation("lifecycle: host architecture is not supported"))?;
        bento_hypervisor::domain_xml(&DomainSpec {
            name: instance.name.clone(),
            uuid: instance.uuid.clone(),
            vcpu: instance.vcpu,
            memory_mib: instance.memory_mib,
            disk_path: self.overlay_path(&instance.uuid).display().to_string(),
            iso_path: with_iso.then(|| self.seed_iso_path(&instance.uuid).display().to_string()),
            network: network.name,
            mac: instance.mac.clone(),
            nested: instance.nested,
            ksm: instance.ksm,
            arch,
        })
        .map_err(Error::caused)
    }

    pub(crate) async fn domain_xml_by_uuid(
        &self,
        instance: &Instance,
        with_iso: bool,
    ) -> Result<String> {
        let owner = self
            .store
            .user_by_id(instance.owner_id)
            .await
            .map_err(|error| {
                Error::operation(format!(
                    "lifecycle: owner of {}: {error}",
                    instance.name,
                    error = bento_types::error_chain(&*error)
                ))
            })?;
        self.domain_xml(instance, &owner, with_iso)
    }
}

/// Makes an ID for an instance, process, or request (MULTI-NODE 11.3).
pub fn random_uuid() -> String {
    let mut bytes: [u8; 16] = rand::random();
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

pub(crate) struct AddressView(pub(crate) Arc<dyn Store>);

#[async_trait]
impl AddressStore for AddressView {
    async fn used_addresses(
        &self,
        subnet: Ipv4Prefix,
    ) -> std::result::Result<Vec<Ipv4Addr>, bento_network::DynError> {
        let rows = self.0.instances().await?;
        Ok(rows
            .into_iter()
            .filter_map(|instance| instance.address.parse().ok())
            .filter(|address: &Ipv4Addr| subnet.contains(*address))
            .collect())
    }
}

/// Picks the address and slot for a new instance on one machine.
///
/// Slot ownership is deployment-wide, so the address alone says which
/// machine runs the instance (MULTI-NODE 7.2 and 7.3). A new instance
/// therefore takes an address inside a slot its own machine owns. A
/// machine may own several; the lowest-numbered one with a free address
/// wins, so addresses pack densely instead of scattering.
///
/// Returns [`Error::NoSlotForHost`] when the machine owns no active
/// slot, which is the state of a machine that has joined the fleet but
/// has not been given one yet.
pub(crate) async fn allocate_in_owned_slot(
    store: &Arc<dyn Store>,
    host_id: i64,
    subnet: Ipv4Prefix,
) -> Result<(Ipv4Addr, u64)> {
    let deployment = store.deployment().await.map_err(Error::caused)?;
    let slots = Slots::new(deployment.runner_prefix).map_err(Error::caused)?;
    let mut owned: Vec<u64> = store
        .slots()
        .await
        .map_err(Error::caused)?
        .into_iter()
        .filter(|slot| slot.owner_host_id == host_id && slot.state == SlotState::Active)
        .map(|slot| slot.slot)
        .collect();
    owned.sort_unstable();
    if owned.is_empty() {
        return Err(Error::NoSlotForHost { host_id });
    }

    let view = AddressView(store.clone());
    let mut exhausted = None;
    for slot in owned {
        let number = u32::try_from(slot).map_err(Error::caused)?;
        match bento_network::allocate_address(&view, subnet, slots, number).await {
            Ok(address) => return Ok((address, slot)),
            Err(error @ bento_network::Error::AddressesExhausted) => exhausted = Some(error),
            Err(error) => return Err(Error::caused(error)),
        }
    }
    Err(Error::caused(
        exhausted.unwrap_or(bento_network::Error::AddressesExhausted),
    ))
}
