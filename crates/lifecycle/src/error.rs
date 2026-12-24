use std::time::Duration;

use bento_types::{Arch, HostId, State};
use thiserror::Error as ThisError;

use crate::state::TransitionRefused;

/// An error a seam trait ([`crate::Store`], [`crate::Fleet`], and the
/// builders) hands back. Their concrete types live in crates that lifecycle
/// does not depend on. The boxed error stays in the source chain, so the
/// HTTP layer can still downcast to the store's error type (SPEC 8.1, 10.2).
pub type SeamError = Box<dyn std::error::Error + Send + Sync + 'static>;

pub type Result<T> = std::result::Result<T, Error>;

/// Why a lifecycle action failed.
#[derive(Debug, ThisError)]
pub enum Error {
    /// A required manager setting is empty or zero.
    #[error("manager config needs {0}")]
    Config(&'static str),
    /// Nested virtualization was requested while the KVM module has it off
    /// (SPEC 6.6).
    #[error("nested virtualization is off on this host: {0}")]
    NestedUnavailable(String),
    /// Only growth is supported (SPEC 14.2).
    #[error("disk cannot shrink: {name} has {current_gib} GiB, requested {requested_gib} GiB")]
    DiskShrink {
        name: String,
        current_gib: u64,
        requested_gib: u64,
    },
    /// QEMU holds the write lock of a disk while the domain runs.
    #[error(
        "the disk of {0} can only grow while it is off; stop it first, or resize with a restart"
    )]
    DiskInUse(String),
    /// A retired image cannot back a new instance (SPEC 7.1).
    #[error("image {0} is retired and cannot back a new instance")]
    ImageRetired(String),
    /// The only machine that can take the instance holds no usable version
    /// of the image (SPEC 7.4, 8.2).
    #[error(
        "this machine holds no {}version of {image_name}; run fetch-images",
        arch.map(|arch| format!("{arch} ")).unwrap_or_default()
    )]
    NoImageOnHost {
        image_name: String,
        arch: Option<Arch>,
    },
    /// More vCPUs than one instance may have (SPEC 8.1).
    #[error("an instance may have at most {limit} vCPU, requested {requested}")]
    TooManyVcpu { requested: u32, limit: u32 },
    /// The disk cannot hold the image (SPEC 7.6).
    #[error("disk must be at least {min_gib} GiB for {image_name}")]
    DiskTooSmall { image_name: String, min_gib: u64 },
    /// A request that lacks a required value.
    #[error("{0}")]
    Invalid(&'static str),
    /// A machine without an active runner slot has no address range to
    /// allocate from (SPEC 9.1).
    #[error("host {host_id} owns no active runner slot; give it one before placing an instance")]
    NoSlotForHost { host_id: HostId },
    /// Copying a live overlay could tear the disk image (SPEC 14.2).
    #[error("the copy source must be stopped: {name} is {state}")]
    CopySourceRunning { name: String, state: State },
    /// A copy stays on the machine of its source (SPEC 14.2).
    #[error(
        "a copy cannot move between machines: {name} runs on machine {source_host}, \
         and the copy is for machine {target_host}"
    )]
    CopyAcrossMachines {
        name: String,
        source_host: HostId,
        target_host: HostId,
    },
    /// A domain name changes only while the domain is stopped (SPEC 10.3).
    #[error("stop the instance before renaming it: {name} is {state}")]
    RenameNeedsStop { name: String, state: State },
    /// The row is still `provisioning`: a create or copy that a crash cut
    /// short, or one that failed and kept its row. Only a removal can act
    /// on it (SPEC 14.4).
    #[error("{0} did not finish provisioning; remove it, or create it again")]
    StillProvisioning(String),
    /// The machine that runs the instance cannot be reached (SPEC 15.6).
    #[error("machine {host_id} cannot be reached")]
    HostUnreachable { host_id: HostId },
    /// A create failed on another machine and that machine did not confirm
    /// the domain gone. The row stays, stopped, for the user to remove
    /// (SPEC 14.4).
    #[error(
        "{name} failed to build and its row is kept: the machine did not confirm the domain gone ({unconfirmed})"
    )]
    RowKept {
        name: String,
        unconfirmed: Box<Error>,
        #[source]
        cause: Box<Error>,
    },
    /// Redefining a domain needs a hypervisor that can replace a persistent
    /// definition.
    #[error("the hypervisor cannot redefine domains")]
    NoDefiner,
    /// The store refused or failed a request.
    #[error("store request failed")]
    Store(#[source] SeamError),
    /// A machine refused or failed a request.
    #[error("machine request failed")]
    Fleet(#[source] SeamError),
    #[error("building the seed ISO failed")]
    SeedIso(#[source] SeamError),
    #[error("growing the overlay failed")]
    Overlay(#[source] SeamError),
    #[error("cannot delete the seed ISO of {name}")]
    SeedDelete {
        name: String,
        #[source]
        source: bento_cloudinit::Error,
    },
    /// A libvirt call failed.
    #[error("{action} of {name} failed")]
    Hypervisor {
        action: &'static str,
        name: String,
        #[source]
        source: bento_hypervisor::Error,
    },
    #[error("{action} failed")]
    HypervisorHost {
        action: &'static str,
        #[source]
        source: bento_hypervisor::Error,
    },
    #[error("network plan: {0}")]
    Network(#[from] bento_network::Error),
    #[error("copying the overlay failed")]
    Io(#[source] std::io::Error),
    #[error("{name} was not running after {waited:?}: last state {last}")]
    StartTimeout {
        name: String,
        waited: Duration,
        last: State,
    },
    #[error(transparent)]
    Transition(#[from] TransitionRefused),
}

impl Error {
    pub(crate) fn hypervisor(
        action: &'static str,
        name: &str,
        source: bento_hypervisor::Error,
    ) -> Self {
        Self::Hypervisor {
            action,
            name: name.to_owned(),
            source,
        }
    }
}
