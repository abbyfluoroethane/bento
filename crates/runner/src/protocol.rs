//! What the controller and a runner say to each other.
//!
//! One endpoint takes one [`Envelope`] and answers one [`Reply`]. An
//! operation is an enum variant, so the compiler finds every place that
//! must handle a new one. Nothing here carries a path, a shell command, or
//! nftables text: the runner renders those from its own configuration.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// The protocol this build speaks. A runner accepts only this version.
pub const PROTOCOL_VERSION: u32 = 4;

/// One request from the controller to one runner. Every field outside `op`
/// answers one question: may this request act at all? The fence checks
/// them in a fixed order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub protocol_version: u32,
    /// The `/etc/machine-id` the controller believes it talks to. A request for another machine is refused, so a wrong
    /// endpoint fails loudly. `None` means "whoever answers": the
    /// controller learns the ID that way, so a runner accepts it for a
    /// read and never for a change.
    pub target_machine_id: Option<String>,
    /// The controller epoch. A runner refuses one lower than the highest
    /// it accepted.
    pub epoch: i64,
    /// Which controller process holds the lease.
    pub holder_id: String,
    /// When that lease runs out. A runner refuses an expired lease.
    #[serde(with = "time::serde::rfc3339")]
    pub lease_expires_at: OffsetDateTime,
    /// The controller's clock when it sent this request. The runner
    /// judges the lease on its own clock, so it needs the skew.
    #[serde(with = "time::serde::rfc3339")]
    pub sent_at: OffsetDateTime,
    /// Unique for each attempt. A retried mutation repeats this value, and
    /// the runner answers with the outcome it already recorded.
    pub request_id: String,
    /// The object a change touches and its generation.
    /// Required for a change; absent for a read.
    pub object: Option<ObjectFence>,
    pub op: Operation,
}

/// One object's place in the controller's history.
/// `request_id` catches a message that arrives twice; this catches one
/// that arrives late with an older idea of the object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectFence {
    /// For an instance, its UUID. The name is a label.
    pub object_id: String,
    /// Grows each time the controller changes what it wants. A runner
    /// refuses a lower one.
    pub generation: i64,
    /// A digest of the desired state. Two requests at one generation must
    /// agree, or the runner refuses both.
    pub digest: String,
}

/// The typed operations. A read records nothing. A change
/// names its object, and the runner records its outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Operation {
    /// Who this runner is and what epoch it has accepted.
    Health,
    /// What the machine has: architecture, processors, memory, storage.
    Capabilities,
    /// The domains libvirt knows about on this machine.
    Inventory,
    /// What this machine and its running domains use now.
    Sample,
    /// Make one image version present, fetching it if needed.
    EnsureImage {
        image: ImageRequest,
    },
    /// Delete one image version file that the controller found unused. Idempotent: a file that is gone is already released.
    ReleaseImage {
        checksum: bento_types::Checksum,
    },
    /// Bring this machine's whole network to the described state. The
    /// request is facts, not commands, and applying it twice changes
    /// nothing.
    ApplyNetwork {
        network: bento_network::MachineNetwork,
    },
    /// Build an instance and define its domain. Facts only,
    /// never paths: the runner knows where its storage is.
    ProvisionInstance {
        provision: Box<ProvisionRequest>,
    },
    /// Build an instance from the disk of another one on this machine. The
    /// source must be stopped, and nothing changes it.
    CopyInstance {
        copy: Box<CopyRequest>,
    },
    /// Start a domain that is already defined.
    StartInstance {
        instance: InstanceRef,
    },
    /// Ask the guest to shut down, and destroy it only after the timeout.
    StopInstance {
        instance: InstanceRef,
    },
    RebootInstance {
        instance: InstanceRef,
    },
    /// Destroy a running domain and undefine it with its NVRAM file, and
    /// delete the overlay and seed image it was built from.
    RemoveInstance {
        instance: InstanceRef,
    },
    /// Replace the definition of a built domain and keep its files. A
    /// rename or resize goes here, never to `RemoveInstance`, which
    /// deletes the disk.
    RedefineInstance {
        redefine: Box<RedefineRequest>,
    },
    /// Redefine the domain without the seed CD-ROM and delete the seed
    /// file, after the first boot settled. Idempotent.
    RemoveSeed {
        redefine: Box<RedefineRequest>,
    },
    /// Grow the overlay to `disk_gib`. Only the machine that
    /// holds the file can.
    ResizeDisk {
        instance: InstanceRef,
        disk_gib: u64,
    },
}

/// The facts a machine needs to define an existing instance again. It
/// attaches the seed image only while that file is on the machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedefineRequest {
    /// The instance with the name it is to have.
    pub instance: InstanceRef,
    /// The domain name libvirt has now, for a rename. The machine
    /// undefines it first and keeps the files. A running domain is
    /// refused.
    pub previous_name: Option<String>,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub nested: bool,
    pub ksm: bool,
    /// The libvirt network of the owner, for example `bento-user-1`.
    pub network: String,
    pub mac: bento_types::MacAddr,
    /// The recorded architecture. A machine of another one refuses.
    pub arch: bento_types::Arch,
}

/// Everything a machine needs to build one instance. The controller
/// allocates the identity, address, and MAC and picks the image version; the machine builds the overlay, seed, and domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvisionRequest {
    pub instance: InstanceRef,
    /// The image version to back the overlay, chosen from what this
    /// machine reported holding.
    pub base_checksum: bento_types::Checksum,
    /// The guest architecture; a machine of another architecture refuses.
    pub arch: bento_types::Arch,
    pub disk_gib: u64,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub nested: bool,
    pub ksm: bool,
    /// The libvirt network to attach to, for example `bento-user-1`.
    pub network: String,
    pub mac: bento_types::MacAddr,
    /// What cloud-init writes on first boot.
    pub seed: bento_cloudinit::Seed,
    /// Whether to start the domain once it is defined.
    pub start: bool,
}

/// What a machine needs to build an instance from the disk of another one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyRequest {
    /// The new instance. Its overlay starts as the source's, so
    /// `base_checksum` names the version the source already uses.
    pub provision: ProvisionRequest,
    /// The instance whose overlay is copied, on this same machine.
    pub source: InstanceRef,
    /// Whether `disk_gib` is larger than the source's disk.
    pub grow: bool,
}

/// An image the controller wants a runner to have. A runner fetches what
/// the URL serves now and reports the checksum it got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRequest {
    /// The allowlist entry this belongs to.
    pub name: String,
    /// The architecture of the source; a runner of another one refuses.
    pub arch: bento_types::Arch,
    /// Where to fetch it.
    pub url: String,
    /// When set, the fetched bytes must have this checksum.
    pub pinned: Option<bento_types::Checksum>,
    /// A version the runner may hold. When present on disk, it is kept
    /// and nothing is fetched. `None` fetches what the URL serves now.
    pub have: Option<bento_types::Checksum>,
}

/// Which instance an operation acts on. The UUID is the key and the name
/// is the libvirt domain label; both travel, so a rename in
/// flight cannot misdirect the action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceRef {
    pub uuid: bento_types::InstanceId,
    pub name: String,
}

impl Operation {
    /// Whether the operation changes runner state. A read never records
    /// an epoch.
    pub fn mutates(&self) -> bool {
        match self {
            Operation::Health
            | Operation::Capabilities
            | Operation::Inventory
            | Operation::Sample => false,
            Operation::EnsureImage { .. }
            | Operation::ReleaseImage { .. }
            | Operation::ApplyNetwork { .. }
            | Operation::ProvisionInstance { .. }
            | Operation::CopyInstance { .. }
            | Operation::StartInstance { .. }
            | Operation::StopInstance { .. }
            | Operation::RebootInstance { .. }
            | Operation::RemoveInstance { .. }
            | Operation::RedefineInstance { .. }
            | Operation::RemoveSeed { .. }
            | Operation::ResizeDisk { .. } => true,
        }
    }

    /// An object this change reads and must find at rest, besides the one it
    /// names. The runner locks it too, so that nothing starts the source of
    /// a copy while its disk is read.
    pub fn also_locks(&self) -> Option<String> {
        match self {
            Operation::CopyInstance { copy } => Some(copy.source.uuid.to_string()),
            _ => None,
        }
    }
}

/// What a runner answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Reply {
    Health(Health),
    Capabilities(Capabilities),
    Inventory(Inventory),
    Samples(Samples),
    /// A change that finished, with the state the runner observed after it
    /// acted.
    Changed {
        state: bento_types::State,
    },
    /// The counts let the controller log what changed without asking again.
    NetworkApplied {
        bridges: usize,
        routes_added: usize,
        routes_removed: usize,
        routes_unchanged: usize,
    },
    Provisioned {
        state: bento_types::State,
    },
    /// The version this machine now holds. `checksum` may differ from what
    /// the controller expected, because the URL may have moved on.
    ImageReady {
        name: String,
        arch: bento_types::Arch,
        checksum: bento_types::Checksum,
        /// `false` when the runner had to fetch it.
        already_present: bool,
        size: u64,
        /// The disk size a guest sees, when `qemu-img info` answered.
        virtual_size: Option<u64>,
    },
    /// `deleted` is `false` when the file was already gone.
    ImageReleased {
        checksum: bento_types::Checksum,
        deleted: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub protocol_version: u32,
    /// The durable identity of the machine.
    pub machine_id: String,
    pub hostname: String,
    /// The highest controller epoch this runner has accepted.
    pub accepted_epoch: i64,
    /// The kernel boot ID, which changes on every reboot. A reboot erases
    /// the routes, proxy ARP, and firewall, so the controller resends the
    /// network when it changes. `None` when unreadable.
    pub boot_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub arch: bento_types::Arch,
    pub cpu_count: u64,
    pub memory_total_mib: u64,
    pub storage_total_gib: u64,
    pub storage_available_gib: u64,
    pub hypervisor_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    pub domains: Vec<Domain>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Domain {
    pub uuid: bento_types::InstanceId,
    pub name: String,
    pub state: bento_types::State,
    /// Whether the seed ISO of this instance is still on the machine, which
    /// is what starts the settle timer.
    pub seed_present: bool,
}

/// One reading of a machine and everything running on it.
/// It carries counters and byte counts; the controller turns them into
/// rates, the same way for every machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Samples {
    pub host: HostSample,
    /// Running domains only.
    pub domains: Vec<DomainUsage>,
}

/// Processor time since boot, in the machine's own unit. Only the
/// difference between two readings is used. `None` in [`HostSample`] means
/// the machine could not read it, which is not the same as idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuTimeSample {
    pub total: u64,
    pub idle: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSample {
    pub cpu: Option<CpuTimeSample>,
    pub memory_total_bytes: u64,
    pub memory_available_bytes: u64,
    /// The volume that holds the overlays, not every volume.
    pub storage_total_bytes: u64,
    pub storage_available_bytes: u64,
    pub cpu_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainUsage {
    /// The key; the name may have changed.
    pub uuid: bento_types::InstanceId,
    /// Cumulative processor time since the domain started, in nanoseconds.
    pub cpu_time_ns: u64,
    pub vcpus: u32,
    /// Host memory backing the guest, in KiB, when the domain reports it.
    pub rss_kib: Option<u64>,
    /// Bytes the overlay occupies, not its virtual size.
    pub storage_used_bytes: u64,
}

/// Why a runner refused. A refusal tells the controller something true
/// about itself: it is too old, it talks to the wrong machine, or it no
/// longer holds the lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "refused", rename_all = "snake_case")]
pub enum Refusal {
    #[error("runner speaks protocol {theirs}, the request is protocol {yours}")]
    ProtocolVersion { yours: u32, theirs: u32 },
    #[error("this runner is machine {theirs}, the request is addressed to machine {yours}")]
    WrongMachine { yours: String, theirs: String },
    #[error("a change must name the machine it is meant for")]
    UnaddressedChange,
    #[error("a change must name the object it changes")]
    UnfencedChange,
    #[error("generation {yours} for {object_id} is older than the accepted generation {theirs}")]
    StaleGeneration {
        object_id: String,
        yours: i64,
        theirs: i64,
    },
    #[error("generation {generation} for {object_id} was already accepted wanting something else")]
    GenerationConflict { object_id: String, generation: i64 },
    #[error("epoch {yours} is older than the accepted epoch {theirs}")]
    StaleEpoch { yours: i64, theirs: i64 },
    #[error("the controller lease expired at {at}")]
    LeaseExpired { at: String },
    /// The runner fails closed. A positive value means the runner is ahead
    /// of the controller.
    #[error("the runner clock is {skew_seconds}s from the controller's; it cannot judge the lease")]
    ClockUntrusted { skew_seconds: i64 },
}
