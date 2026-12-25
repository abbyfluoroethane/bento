//! Instance lifecycle: the actions, the state machine, the first-boot seed
//! cleanup, and the restore after a host reboot.
//!
//! The control-plane ordering layer. It drives the data layer, the image and
//! cloud-init builders, and the hypervisors through the traits in [`seams`],
//! and it owns every unwind path between them.

mod actions;
mod copy;
mod error;
pub mod first_boot;
mod fs;
mod manager;
mod new;
mod poller;
mod qemu;
mod reconcile;
mod rename;
mod restore;
mod seams;
mod state;

pub use actions::{Apply, ResizeRequest, ResizeResult};
pub use error::{Error, Result, SeamError};
pub use fs::copy_file;
pub use manager::{Config, Manager};
pub use new::{GUEST_USER, NewRequest};
pub use qemu::{CommandRunner, QemuImgResizer, ResizeError, RunError};
pub use reconcile::ReconcileReport;
pub use seams::{
    CopySpec, FixedNested, Fleet, HostNested, IsoBuilder, NestedProbe, OverlayResizer, Placed,
    ProvisionSpec, RedefineSpec, Store,
};
pub use state::{TransitionRefused, poll_observation};

#[cfg(test)]
mod tests;
