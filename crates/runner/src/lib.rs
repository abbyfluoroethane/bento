//! The runner service: what one machine does for the controller (SPEC 15).
//!
//! This crate holds what does not touch the host: the wire types, the fence
//! that decides whether a request may act, and the HTTP transport. What a
//! runner does to libvirt sits behind [`Host`], so every rule here is
//! tested without a hypervisor.

pub mod client;
pub mod fence;
pub mod protocol;
pub mod seed;
pub mod server;
pub mod store;

use bento_types::{Checksum, State};

pub use client::{ClientError, RunnerClient};
pub use fence::{Admission, Clock, Fence, FenceConfig, FenceStore, ObjectGuard, SystemClock};
pub use protocol::{
    Capabilities, CpuTimeSample, Domain, DomainUsage, Envelope, Health, HostSample, ImageRequest,
    InstanceRef, Inventory, ObjectFence, Operation, PROTOCOL_VERSION, ProvisionRequest,
    RedefineRequest, Refusal, Reply, Samples,
};
pub use store::SqliteFence;

/// What a runner can do to the machine it runs on. The seam lets the
/// protocol, the fence, and the dispatch run against a fake.
#[async_trait::async_trait]
pub trait Host: Send + Sync {
    async fn health(&self) -> Result<Health, HostError>;
    async fn capabilities(&self) -> Result<Capabilities, HostError>;
    async fn inventory(&self) -> Result<Inventory, HostError>;
    async fn sample(&self) -> Result<Samples, HostError>;
    async fn ensure_image(&self, image: &ImageRequest) -> Result<Reply, HostError>;
    /// Deletes a version file. Returns whether a file was there.
    async fn release_image(&self, checksum: &Checksum) -> Result<bool, HostError>;
    /// Idempotent: the same state applied twice changes nothing (SPEC 9.8).
    async fn apply_network(
        &self,
        network: &bento_network::MachineNetwork,
    ) -> Result<Reply, HostError>;
    /// Builds overlay, seed image, and domain (SPEC 15.6).
    async fn provision(&self, request: &ProvisionRequest) -> Result<Reply, HostError>;
    /// The power actions answer with the state the machine observed after.
    async fn start(&self, instance: &InstanceRef) -> Result<State, HostError>;
    async fn stop(&self, instance: &InstanceRef) -> Result<State, HostError>;
    async fn reboot(&self, instance: &InstanceRef) -> Result<State, HostError>;
    async fn remove(&self, instance: &InstanceRef) -> Result<State, HostError>;
    /// Defines an existing instance again and keeps its files. A rename
    /// undefines the previous name first.
    async fn redefine(&self, request: &RedefineRequest) -> Result<State, HostError>;
    /// Redefines without the seed CD-ROM, then deletes the seed file.
    async fn remove_seed(&self, request: &RedefineRequest) -> Result<State, HostError>;
    /// Grows the overlay to `disk_gib`; it never shrinks (SPEC 14.2).
    async fn resize_disk(&self, instance: &InstanceRef, disk_gib: u64) -> Result<State, HostError>;
}

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("this machine is {host}, the request is for {requested}")]
    WrongArch {
        host: bento_types::Arch,
        requested: bento_types::Arch,
    },
    #[error("this machine's architecture is not supported")]
    UnsupportedArch,
    /// A host operation failed. `what` says which; the source says why.
    #[error("{what}")]
    Failed {
        what: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("fence")]
    Fence(#[from] fence::Error),
    #[error("encode the recorded outcome")]
    Encode(#[source] serde_json::Error),
    #[error("the request task failed")]
    Task(#[source] tokio::task::JoinError),
}

impl HostError {
    pub fn failed(
        what: impl Into<String>,
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        HostError::Failed {
            what: what.into(),
            source: source.into(),
        }
    }
}

/// Runs one request through the fence and then the host. Every request
/// takes the same path in the same order.
pub async fn serve_one(
    fence: &Fence,
    host: &dyn Host,
    envelope: Envelope,
) -> Result<Outcome, HostError> {
    // One change at a time for each object, from admission to the record
    // of its outcome (SPEC 15.5). A read has no object to wait for.
    let _guard = match (&envelope.object, envelope.op.mutates()) {
        (Some(object), true) => Some(fence.lock_object(&object.object_id).await),
        _ => None,
    };
    match fence.admit(&envelope)? {
        Admission::Refused(refusal) => Ok(Outcome::Refused(refusal)),
        Admission::AlreadyDone(recorded) => Ok(Outcome::Replayed(recorded)),
        Admission::Allowed => {
            let reply = execute(host, &envelope.op).await?;
            // Recorded before the answer leaves, so a retry after a lost
            // reply is answered from memory (SPEC 15.5).
            if envelope.op.mutates() {
                let recorded = serde_json::to_string(&reply).map_err(HostError::Encode)?;
                fence.finish(&envelope.request_id, &recorded)?;
            }
            Ok(Outcome::Done(reply))
        }
    }
}

async fn execute(host: &dyn Host, op: &Operation) -> Result<Reply, HostError> {
    let changed = |state| Reply::Changed { state };
    Ok(match op {
        Operation::Health => Reply::Health(host.health().await?),
        Operation::Capabilities => Reply::Capabilities(host.capabilities().await?),
        Operation::Inventory => Reply::Inventory(host.inventory().await?),
        Operation::Sample => Reply::Samples(host.sample().await?),
        Operation::EnsureImage { image } => host.ensure_image(image).await?,
        Operation::ReleaseImage { checksum } => Reply::ImageReleased {
            checksum: checksum.clone(),
            deleted: host.release_image(checksum).await?,
        },
        Operation::ApplyNetwork { network } => host.apply_network(network).await?,
        Operation::ProvisionInstance { provision } => host.provision(provision).await?,
        Operation::StartInstance { instance } => changed(host.start(instance).await?),
        Operation::StopInstance { instance } => changed(host.stop(instance).await?),
        Operation::RebootInstance { instance } => changed(host.reboot(instance).await?),
        Operation::RemoveInstance { instance } => changed(host.remove(instance).await?),
        Operation::RedefineInstance { redefine } => changed(host.redefine(redefine).await?),
        Operation::RemoveSeed { redefine } => changed(host.remove_seed(redefine).await?),
        Operation::ResizeDisk { instance, disk_gib } => {
            changed(host.resize_disk(instance, *disk_gib).await?)
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done(Reply),
    /// The request already ran; this is what it answered.
    Replayed(String),
    Refused(Refusal),
}

#[cfg(test)]
mod tests;
