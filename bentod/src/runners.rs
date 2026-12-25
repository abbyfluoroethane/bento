//! The controller's view of the runners: health polls, image sync, network
//! sync, restore, and first-boot cleanup.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use bento_runner::{
    ClientError, Envelope, ImageRequest, ObjectFence, Operation, PROTOCOL_VERSION, Reply,
};
use bento_store::{HostSeen, Store};
use bento_types::{Checksum, Host, HostHealth, HostId, Image, ImageVersion, InstanceId, Lease};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

mod local;
pub(crate) use local::admit_guest_range;
mod phases;

use phases::{HostNet, RestoreState};

/// How often the controller checks each configured runner.
pub(crate) const INTERVAL: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const IMAGE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// A copy reads and writes a whole overlay, which can take minutes on a slow
/// disk.
const COPY_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Why one runner call failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CallError {
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("runner request timed out after {} seconds", .0.as_secs())]
    TimedOut(Duration),
}

/// What can go wrong sending work to one machine, before or after the call.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RunnerError {
    #[error("machine {0} has no endpoint")]
    NoEndpoint(String),
    #[error("machine {0} has not reported its machine identity")]
    NoIdentity(String),
    #[error("machine {0} has not reported its architecture")]
    NoArch(String),
    #[error("no controller holds the lease, so nothing may change another machine")]
    NoLease,
    #[error("machine answered {got} to a {asked} request")]
    WrongReply { asked: &'static str, got: String },
    #[error("machine answered {name:?} for {got_arch}, expected {expected:?} for {expected_arch}")]
    ImageMismatch {
        name: String,
        got_arch: bento_types::Arch,
        expected: String,
        expected_arch: bento_types::Arch,
    },
    #[error("{0:?} is not an instance change")]
    NotInstanceChange(Operation),
    #[error(transparent)]
    Call(#[from] CallError),
}

fn wrong_reply(asked: &'static str, got: Reply) -> RunnerError {
    RunnerError::WrongReply {
        asked,
        got: format!("{got:?}"),
    }
}

fn endpoint_of(host: &Host) -> Result<&str, RunnerError> {
    host.endpoint
        .as_deref()
        .ok_or_else(|| RunnerError::NoEndpoint(host.name.clone()))
}

/// The network seam for one runner call. Tests use an in-memory fake.
#[async_trait]
trait Client: Send + Sync {
    async fn call(&self, endpoint: &str, envelope: Envelope) -> Result<Reply, ClientError>;
}

struct HttpClient;

#[async_trait]
impl Client for HttpClient {
    async fn call(&self, endpoint: &str, envelope: Envelope) -> Result<Reply, ClientError> {
        bento_runner::client::RunnerClient::new(endpoint)
            .call(envelope)
            .await
    }
}

/// Where a process gets the lease it speaks under. Only the
/// controller holds it. Another process of the deployment, such as the SSH
/// frontend or `bentod sync-images` beside a running `serve`, names the
/// lease the controller holds rather than taking a second one; the runner
/// orders their work by epoch and object generation either way.
#[derive(Clone)]
pub(crate) enum LeaseSource {
    Held(watch::Receiver<Lease>),
    Current(Store),
}

impl LeaseSource {
    async fn lease(&self) -> Result<Lease> {
        match self {
            LeaseSource::Held(receiver) => Ok(receiver.borrow().clone()),
            LeaseSource::Current(store) => Ok(store.lease().await?.ok_or(RunnerError::NoLease)?),
        }
    }
}

/// One image version reported by one runner.
#[derive(Debug)]
pub(crate) struct HostImage {
    pub(crate) checksum: Checksum,
}

/// Sends fenced image work and records the version each runner reports.
#[derive(Clone)]
pub(crate) struct ImageSync {
    store: Store,
    client: Arc<dyn Client>,
    lease: LeaseSource,
    request_timeout: Duration,
}

impl ImageSync {
    pub(crate) fn new(store: Store, lease: LeaseSource) -> Self {
        Self::with_client(store, lease, Arc::new(HttpClient))
    }

    fn with_client(store: Store, lease: LeaseSource, client: Arc<dyn Client>) -> Self {
        Self {
            store,
            client,
            lease,
            request_timeout: IMAGE_TIMEOUT,
        }
    }

    /// Syncs the allowlist to one runner, keeping the version it already
    /// uses for each image, then collects what it no longer needs.
    async fn sync_host(&self, host: &Host) -> Result<()> {
        for image in self.store.images().await? {
            let have = self
                .store
                .host_current_version(host.id, &image.name)
                .await?
                .map(|version| version.checksum);
            if let Err(error) = self.ensure(host, &image, have).await {
                tracing::warn!(
                    runner_id = host.id.0,
                    runner = %host.name,
                    image = %image.name,
                    error = %format!("{error:#}"),
                    "runner image sync failed"
                );
            }
        }
        if let Err(error) = self.collect(host).await {
            tracing::warn!(runner = %host.name, error = %format!("{error:#}"), "runner image collection failed");
        }
        Ok(())
    }

    /// Makes one runner fetch or keep an image and records its answer. The
    /// source is the one for the runner's own architecture; an image with
    /// none is skipped and answers `None`.
    pub(crate) async fn ensure(
        &self,
        host: &Host,
        image: &Image,
        have: Option<Checksum>,
    ) -> Result<Option<HostImage>> {
        if host.machine_id.is_none() {
            return Err(RunnerError::NoIdentity(host.name.clone()).into());
        }
        let arch = self
            .store
            .host_observation(host.id)
            .await?
            .and_then(|seen| seen.arch)
            .ok_or_else(|| RunnerError::NoArch(host.name.clone()))?;
        let Some(source) = image.source(arch) else {
            tracing::info!(runner = %host.name, image = %image.name, %arch, "no source for this architecture, skipped");
            return Ok(None);
        };
        let held = self
            .store
            .host_current_version(host.id, &image.name)
            .await?
            .map(|version| version.checksum);
        let request = ImageRequest {
            name: image.name.clone(),
            arch,
            url: source.url.clone(),
            pinned: source.pinned.clone(),
            have,
        };
        let digest = image_digest(&request);
        let reply = self
            .dispatch(
                host,
                request.name.clone(),
                &digest,
                Operation::EnsureImage { image: request },
            )
            .await?;
        let Reply::ImageReady {
            name,
            arch: reported_arch,
            checksum,
            already_present: _,
            size,
            virtual_size,
        } = reply
        else {
            return Err(wrong_reply("image", reply).into());
        };
        if name != image.name || reported_arch != arch {
            return Err(RunnerError::ImageMismatch {
                name,
                got_arch: reported_arch,
                expected: image.name.clone(),
                expected_arch: arch,
            }
            .into());
        }
        let gained = held.as_ref() != Some(&checksum);
        self.store
            .record_host_image(
                host.id,
                ImageVersion {
                    checksum: checksum.clone(),
                    image_name: name.clone(),
                    arch,
                    size,
                    virtual_size,
                    fetched_at: time::OffsetDateTime::now_utc(),
                },
                true,
            )
            .await?;
        if gained {
            tracing::info!(runner_id = host.id.0, runner = %host.name, image = %name, %checksum, "runner gained image version");
        }
        Ok(Some(HostImage { checksum }))
    }

    /// Asks the runner to delete each version that is not current there and
    /// is no instance's base, then forgets it. The runner holds
    /// its store lock while it deletes.
    async fn collect(&self, host: &Host) -> Result<()> {
        for version in self.store.unused_image_versions(host.id).await? {
            // One version the runner keeps, such as one that a disk there
            // still uses, does not hold up the others. Its row stays, so a
            // later pass asks again.
            if let Err(error) = self.release(host, &version.checksum).await {
                tracing::warn!(
                    runner = %host.name,
                    checksum = %version.checksum,
                    error = %format!("{error:#}"),
                    "runner image version not released"
                );
            }
        }
        Ok(())
    }

    async fn release(&self, host: &Host, checksum: &Checksum) -> Result<()> {
        let reply = self
            .dispatch(
                host,
                format!("image:{checksum}"),
                "release",
                Operation::ReleaseImage {
                    checksum: checksum.clone(),
                },
            )
            .await?;
        let Reply::ImageReleased { deleted, .. } = reply else {
            return Err(wrong_reply("image release", reply).into());
        };
        self.store.release_host_image(host.id, checksum).await?;
        tracing::info!(runner = %host.name, %checksum, deleted, "runner image version released");
        Ok(())
    }

    async fn dispatch(
        &self,
        host: &Host,
        object_id: String,
        digest: &str,
        op: Operation,
    ) -> Result<Reply> {
        let endpoint = endpoint_of(host)?;
        let current = self.lease.lease().await?;
        let generation = self
            .store
            .next_dispatch_generation(object_id.clone(), current.epoch)
            .await?;
        let object = ObjectFence {
            object_id,
            generation,
            digest: digest.to_owned(),
        };
        Ok(send(
            self.client.as_ref(),
            endpoint,
            host,
            &current,
            op,
            Some(object),
            self.request_timeout,
        )
        .await?)
    }
}

fn image_digest(request: &ImageRequest) -> String {
    let mut hasher = Sha256::new();
    digest_field(&mut hasher, &request.name);
    digest_field(&mut hasher, request.arch.as_str());
    digest_field(&mut hasher, &request.url);
    for checksum in [&request.pinned, &request.have] {
        match checksum {
            Some(checksum) => {
                hasher.update([1]);
                digest_field(&mut hasher, &checksum.to_string());
            }
            None => hasher.update([0]),
        }
    }
    Checksum::from_digest(&hasher.finalize().into()).to_string()
}

fn digest_field(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_be_bytes());
    hasher.update(value.as_bytes());
}

/// What `NetworkSync` did for one machine.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Applied {
    /// The machine acknowledged an apply.
    Sent,
    /// Nothing was sent: the same state was acknowledged a short time ago.
    Unchanged,
}

/// Restores the instances of one runner after a restart.
/// Tests use a recording fake.
#[async_trait]
pub(crate) trait HostRestore: Send + Sync {
    async fn restore_host(&self, host_id: HostId) -> Result<()>;
}

/// Sends each machine the network it should have. The state is a
/// full description and applying it twice changes nothing, so a machine
/// converges by being told the whole answer again.
#[derive(Clone)]
pub(crate) struct NetworkSync {
    store: Store,
    client: Arc<dyn Client>,
    lease: watch::Receiver<Lease>,
    plan: bento_network::Plan,
    high_ports: bento_network::PortRange,
    /// The machine running the frontends and `serve`. Every other machine
    /// permits it to reach a guest's published ports (rule R7).
    controller_host_id: HostId,
    /// What each machine last acknowledged. Saves a call when nothing
    /// changed; correctness does not depend on it.
    hosts: Arc<Mutex<HashMap<HostId, HostNet>>>,
    /// Routes and proxy ARP of the controller's own machine.
    routes: Arc<dyn bento_network::RouteApplier>,
    local_routed: Arc<std::sync::atomic::AtomicBool>,
    firewalld: Arc<bento_network::Firewalld>,
    request_timeout: Duration,
}

impl NetworkSync {
    pub(crate) fn new(
        store: Store,
        lease: watch::Receiver<Lease>,
        plan: bento_network::Plan,
        high_ports: bento_network::PortRange,
        controller_host_id: HostId,
    ) -> Self {
        Self {
            store,
            client: Arc::new(HttpClient),
            lease,
            plan,
            high_ports,
            controller_host_id,
            hosts: Arc::default(),
            routes: Arc::new(bento_network::IpRouteApplier::new(plan.range())),
            local_routed: Arc::default(),
            // A test must not change the firewall of the machine it runs on.
            #[cfg(test)]
            firewalld: Arc::new(bento_network::Firewalld::new("/nonexistent/firewall-cmd")),
            #[cfg(not(test))]
            firewalld: Arc::default(),
            request_timeout: REQUEST_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_client(mut self, client: Arc<dyn Client>) -> Self {
        self.client = client;
        self
    }

    #[cfg(test)]
    fn with_routes(mut self, routes: Arc<dyn bento_network::RouteApplier>) -> Self {
        self.routes = routes;
        self
    }

    /// Notes the boot ID a machine reported. Returns true when it changed:
    /// the machine rebooted, so its network is resent and the caller
    /// restores its instances.
    pub(crate) async fn note_boot(&self, host_id: HostId, boot_id: Option<&str>) -> bool {
        let changed = self
            .hosts
            .lock()
            .await
            .entry(host_id)
            .or_default()
            .note_boot(boot_id);
        if changed {
            tracing::info!(
                runner_id = host_id.0,
                "runner rebooted, so its network is resent"
            );
        }
        changed
    }

    /// Brings one machine's network to what the database says and records
    /// whether that worked. Returns true when converged: the
    /// apply worked, or was skipped because the same state was acknowledged
    /// recently. A skip writes nothing, so it never clears an error.
    pub(crate) async fn converge(&self, host: &Host) -> bool {
        match self.sync_host(host).await {
            Ok(Applied::Unchanged) => true,
            Ok(Applied::Sent) => {
                self.record_result(host.id, None).await;
                true
            }
            Err(error) => {
                tracing::warn!(runner_id = host.id.0, runner = %host.name, error = %format!("{error:#}"), "runner network sync failed");
                self.record_result(host.id, Some(format!("{error:#}")))
                    .await;
                false
            }
        }
    }

    /// A failure to write the result is logged: the poll must go on.
    async fn record_result(&self, host_id: HostId, failure: Option<String>) {
        if let Err(error) = self.store.record_network_result(host_id, failure).await {
            tracing::warn!(runner_id = host_id.0, %error, "could not record the network result");
        }
    }

    async fn sync_host(&self, host: &Host) -> Result<Applied> {
        let result = self.apply(host).await;
        if result.is_err() {
            self.hosts.lock().await.entry(host.id).or_default().failed();
        }
        result
    }

    async fn apply(&self, host: &Host) -> Result<Applied> {
        if host.machine_id.is_none() {
            return Err(RunnerError::NoIdentity(host.name.clone()).into());
        }
        let network = crate::netstate::machine_network(
            &self.store,
            self.plan,
            self.high_ports,
            host.id,
            self.controller_host_id,
        )
        .await?;
        // Refused here, so a plan that would black-hole traffic never
        // leaves the controller.
        network.check()?;

        let digest = digest_of(&serde_json::to_string(&network)?);
        if self
            .hosts
            .lock()
            .await
            .entry(host.id)
            .or_default()
            .is_current(&digest, Instant::now())
        {
            return Ok(Applied::Unchanged);
        }

        let endpoint = endpoint_of(host)?;
        let current = self.lease.borrow().clone();
        let object_id = format!("network:{}", host.id);
        let generation = self
            .store
            .next_dispatch_generation(object_id.clone(), current.epoch)
            .await?;
        let object = ObjectFence {
            object_id,
            generation,
            digest: digest.clone(),
        };
        let reply = send(
            self.client.as_ref(),
            endpoint,
            host,
            &current,
            Operation::ApplyNetwork { network },
            Some(object),
            self.request_timeout,
        )
        .await?;
        let Reply::NetworkApplied {
            bridges,
            routes_added,
            routes_removed,
            routes_unchanged,
        } = reply
        else {
            return Err(wrong_reply("network", reply).into());
        };
        self.hosts
            .lock()
            .await
            .entry(host.id)
            .or_default()
            .acked(digest, Instant::now());
        if routes_added + routes_removed > 0 {
            tracing::info!(
                runner_id = host.id.0,
                runner = %host.name,
                bridges,
                added = routes_added,
                removed = routes_removed,
                unchanged = routes_unchanged,
                "runner network changed"
            );
        }
        Ok(Applied::Sent)
    }
}

#[cfg(test)]
#[path = "runners_network_tests.rs"]
mod network_sync_tests;

fn digest_of(body: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(body.as_bytes());
    Checksum::from_digest(&hasher.finalize().into()).to_string()
}

/// Sends instance work to the machine that runs it. Every change names its
/// object and generation, so a request that arrives late cannot build an
/// instance the controller has since given up on.
#[derive(Clone)]
pub(crate) struct InstanceSync {
    client: Arc<dyn Client>,
    lease: LeaseSource,
    /// The generation comes from the database, not a counter in this
    /// process, because more than one process dispatches.
    store: Store,
    request_timeout: Duration,
}

impl InstanceSync {
    /// For the controller, which holds and renews the lease.
    pub(crate) fn new(store: Store, lease: watch::Receiver<Lease>) -> Self {
        Self::with_source(store, LeaseSource::Held(lease), Arc::new(HttpClient))
    }

    /// For another process of the deployment, such as the SSH frontend. It
    /// reads the lease rather than holding one.
    pub(crate) fn following(store: Store) -> Self {
        Self::with_source(
            store.clone(),
            LeaseSource::Current(store),
            Arc::new(HttpClient),
        )
    }

    fn with_source(store: Store, lease: LeaseSource, client: Arc<dyn Client>) -> Self {
        Self {
            client,
            lease,
            store,
            // A create makes and resizes a qcow2 overlay, which is slower
            // than a poll.
            request_timeout: Duration::from_secs(5 * 60),
        }
    }

    /// Builds one instance on one machine and returns what it observed.
    pub(crate) async fn provision(
        &self,
        host: &Host,
        spec: &bento_lifecycle::ProvisionSpec,
    ) -> Result<bento_types::State> {
        if host.machine_id.is_none() {
            return Err(RunnerError::NoIdentity(host.name.clone()).into());
        }
        self.change(
            host,
            Operation::ProvisionInstance {
                provision: Box::new(provision_request(spec)),
            },
        )
        .await
    }

    /// Builds one instance from the disk of another one on the same machine
    /// and returns what it observed.
    pub(crate) async fn copy(
        &self,
        host: &Host,
        spec: &bento_lifecycle::CopySpec,
    ) -> Result<bento_types::State> {
        if host.machine_id.is_none() {
            return Err(RunnerError::NoIdentity(host.name.clone()).into());
        }
        let copy = bento_runner::CopyRequest {
            provision: provision_request(&spec.provision),
            source: instance_ref(&spec.source),
            grow: spec.provision.instance.disk_gib > spec.source.disk_gib,
        };
        self.change_within(
            host,
            Operation::CopyInstance {
                copy: Box::new(copy),
            },
            COPY_TIMEOUT,
        )
        .await
    }

    /// Removes what one machine has of an instance, by UUID. The request
    /// goes out whether or not the machine lists a domain, because it may
    /// still be building one: the runner then answers after that build.
    pub(crate) async fn discard(
        &self,
        host: &Host,
        instance: &bento_types::Instance,
    ) -> Result<()> {
        self.change(
            host,
            Operation::RemoveInstance {
                instance: instance_ref(instance),
            },
        )
        .await?;
        Ok(())
    }

    /// Defines an existing instance again on its own machine and keeps its
    /// files. A rename and a resize go here, never to `RemoveInstance`.
    pub(crate) async fn redefine(
        &self,
        host: &Host,
        request: bento_runner::RedefineRequest,
    ) -> Result<bento_types::State> {
        self.change(
            host,
            Operation::RedefineInstance {
                redefine: Box::new(request),
            },
        )
        .await
    }

    /// Detaches and deletes the seed of an instance that finished first
    /// boot.
    pub(crate) async fn remove_seed(
        &self,
        host: &Host,
        request: bento_runner::RedefineRequest,
    ) -> Result<bento_types::State> {
        self.change(
            host,
            Operation::RemoveSeed {
                redefine: Box::new(request),
            },
        )
        .await
    }

    pub(crate) async fn resize_disk(
        &self,
        host: &Host,
        instance: bento_runner::InstanceRef,
        disk_gib: u64,
    ) -> Result<bento_types::State> {
        self.change(host, Operation::ResizeDisk { instance, disk_gib })
            .await
    }

    /// Sends a read, which names no object and records no generation.
    pub(crate) async fn read(&self, host: &Host, op: Operation) -> Result<Reply> {
        let endpoint = endpoint_of(host)?;
        let current = self.lease.lease().await?;
        Ok(send(
            self.client.as_ref(),
            endpoint,
            host,
            &current,
            op,
            None,
            Duration::from_secs(10),
        )
        .await?)
    }

    /// Sends a change to one instance and returns the state the machine
    /// observed after it.
    pub(crate) async fn change(&self, host: &Host, op: Operation) -> Result<bento_types::State> {
        self.change_within(host, op, self.request_timeout).await
    }

    async fn change_within(
        &self,
        host: &Host,
        op: Operation,
        timeout: Duration,
    ) -> Result<bento_types::State> {
        let endpoint = endpoint_of(host)?;
        let uuid = match &op {
            Operation::StartInstance { instance }
            | Operation::StopInstance { instance }
            | Operation::RebootInstance { instance }
            | Operation::RemoveInstance { instance }
            | Operation::ResizeDisk { instance, .. } => instance.uuid,
            Operation::ProvisionInstance { provision } => provision.instance.uuid,
            Operation::CopyInstance { copy } => copy.provision.instance.uuid,
            Operation::RedefineInstance { redefine } | Operation::RemoveSeed { redefine } => {
                redefine.instance.uuid
            }
            other => return Err(RunnerError::NotInstanceChange(other.clone()).into()),
        };
        let current = self.lease.lease().await?;
        let digest = digest_of(&serde_json::to_string(&op)?);
        // The UUID is the object; the name is a label.
        let generation = self
            .store
            .next_dispatch_generation(uuid.to_string(), current.epoch)
            .await?;
        let object = ObjectFence {
            object_id: uuid.to_string(),
            generation,
            digest,
        };
        let reply = send(
            self.client.as_ref(),
            endpoint,
            host,
            &current,
            op,
            Some(object),
            timeout,
        )
        .await?;
        match reply {
            Reply::Changed { state } | Reply::Provisioned { state } => Ok(state),
            other => Err(wrong_reply("instance change", other).into()),
        }
    }
}

fn instance_ref(instance: &bento_types::Instance) -> bento_runner::InstanceRef {
    bento_runner::InstanceRef {
        uuid: instance.uuid,
        name: instance.name.clone(),
    }
}

fn provision_request(spec: &bento_lifecycle::ProvisionSpec) -> bento_runner::ProvisionRequest {
    let instance = &spec.instance;
    bento_runner::ProvisionRequest {
        instance: instance_ref(instance),
        base_checksum: instance.base_checksum.clone(),
        arch: instance.arch,
        disk_gib: instance.disk_gib,
        vcpu: instance.vcpu,
        memory_mib: instance.memory_mib,
        nested: instance.nested,
        ksm: instance.ksm,
        network: spec.network.clone(),
        mac: instance.mac,
        seed: spec.seed.clone(),
        start: spec.start,
    }
}

/// Reads what another machine and its guests use, for the dashboard charts. A read: no generation, nothing recorded on the runner.
pub(crate) struct RunnerSampler {
    sync: InstanceSync,
}

impl RunnerSampler {
    pub(crate) fn new(sync: InstanceSync) -> Self {
        Self { sync }
    }
}

#[async_trait]
impl crate::metrics::RemoteSampler for RunnerSampler {
    async fn sample(&self, host: &Host) -> anyhow::Result<bento_runner::Samples> {
        match self.sync.read(host, Operation::Sample).await? {
            Reply::Samples(samples) => Ok(samples),
            other => Err(wrong_reply("sample", other).into()),
        }
    }
}

/// One machine's hypervisor, reached through its runner. The lifecycle code
/// above it does not branch on where an instance lives.
pub(crate) struct RunnerHypervisor {
    sync: InstanceSync,
    host: Host,
}

impl RunnerHypervisor {
    pub(crate) fn new(sync: InstanceSync, host: Host) -> Self {
        Self { sync, host }
    }

    async fn act(
        &self,
        op: impl Fn(bento_runner::InstanceRef) -> Operation,
        name: &str,
        uuid: InstanceId,
        removing: bool,
    ) -> std::result::Result<bento_types::State, bento_hypervisor::Error> {
        // The UUID picks the domain; a name can belong to another guest.
        // A missing domain is `DomainNotFound`, as from a local libvirt; the
        // lifecycle removes a row whose domain is gone on that.
        let domains = bento_hypervisor::Hypervisor::list(self).await?;
        let name_is_taken = domains.iter().any(|domain| domain.name == name);
        let listed = domains.into_iter().find(|domain| domain.uuid == uuid);
        let name = match listed {
            // The machine's own label, which a rename whose reply was lost
            // leaves different from the row's.
            Some(domain) => domain.name,
            // A remove whose domain is gone may still have files to delete,
            // because an earlier attempt can stop between undefine and
            // unlink. The files carry the UUID, so the request goes out.
            // A runner from before the UUID check removes by name alone, so
            // it must not get a name that another guest has: the UUID
            // stands in for it, and no domain has that name.
            None if removing && name_is_taken => uuid.to_string(),
            None if removing => name.to_owned(),
            None => return Err(bento_hypervisor::Error::DomainNotFound(name.to_owned())),
        };
        let instance = bento_runner::InstanceRef { uuid, name };
        self.sync
            .change(&self.host, op(instance))
            .await
            .map_err(|error| bento_hypervisor::Error::Remote(format!("{error:#}")))
    }
}

#[async_trait]
impl bento_hypervisor::Hypervisor for RunnerHypervisor {
    async fn create(&self, _xml: &str) -> std::result::Result<(), bento_hypervisor::Error> {
        // A domain on another machine is built by `Fleet::provision` from
        // facts, not from XML.
        Err(bento_hypervisor::Error::Remote(
            "a domain on another machine is defined by provisioning it, not by XML".into(),
        ))
    }

    async fn start(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<(), bento_hypervisor::Error> {
        self.act(
            |instance| Operation::StartInstance { instance },
            name,
            uuid,
            false,
        )
        .await
        .map(|_| ())
    }

    async fn stop(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<bento_hypervisor::StopResult, bento_hypervisor::Error> {
        // The machine reports the observed state, not how the stop went.
        self.act(
            |instance| Operation::StopInstance { instance },
            name,
            uuid,
            false,
        )
        .await
        .map(|_| bento_hypervisor::StopResult::Graceful)
    }

    async fn reboot(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<(), bento_hypervisor::Error> {
        self.act(
            |instance| Operation::RebootInstance { instance },
            name,
            uuid,
            false,
        )
        .await
        .map(|_| ())
    }

    async fn remove(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<(), bento_hypervisor::Error> {
        self.act(
            |instance| Operation::RemoveInstance { instance },
            name,
            uuid,
            true,
        )
        .await
        .map(|_| ())
    }

    async fn list(
        &self,
    ) -> std::result::Result<Vec<bento_hypervisor::DomainInfo>, bento_hypervisor::Error> {
        let reply = self
            .sync
            .read(&self.host, Operation::Inventory)
            .await
            .map_err(|error| bento_hypervisor::Error::Remote(format!("{error:#}")))?;
        match reply {
            Reply::Inventory(inventory) => Ok(inventory
                .domains
                .into_iter()
                .map(|domain| bento_hypervisor::DomainInfo {
                    name: domain.name,
                    uuid: domain.uuid,
                    state: domain.state,
                })
                .collect()),
            other => Err(bento_hypervisor::Error::Remote(
                wrong_reply("inventory", other).to_string(),
            )),
        }
    }

    async fn state(
        &self,
        name: &str,
        uuid: InstanceId,
    ) -> std::result::Result<bento_types::State, bento_hypervisor::Error> {
        self.list()
            .await?
            .into_iter()
            .find(|domain| domain.uuid == uuid)
            .map(|domain| domain.state)
            .ok_or_else(|| bento_hypervisor::Error::DomainNotFound(name.to_owned()))
    }
}

/// Polls all runner endpoints and records their last known state.
#[derive(Clone)]
pub(crate) struct PollTask {
    store: Store,
    client: Arc<dyn Client>,
    lease: watch::Receiver<Lease>,
    request_timeout: Duration,
    /// Absent in tests that only exercise health polling.
    network: Option<NetworkSync>,
    /// This machine. The lifecycle poller observes its instances against
    /// local libvirt, so the runner poll leaves them alone.
    local_host_id: Option<HostId>,
    /// Starts the instances of a runner that restarted.
    restore: Option<Arc<dyn HostRestore>>,
    /// Shared with the poll tasks, which keep a `starting` row while a
    /// restore runs for its machine.
    restores: Arc<std::sync::Mutex<RestoreState>>,
    /// The first-boot settle state of the instances of each machine.
    seeds: Arc<std::sync::Mutex<HashMap<HostId, bento_lifecycle::first_boot::SeedTracker>>>,
    instances: InstanceSync,
}

/// What `PollTask::run` keeps between sweeps.
#[derive(Default)]
struct Sweep {
    image_tasks: JoinSet<(HostId, Result<()>)>,
    /// Which host each image task works for. A host here is not synced
    /// again, and a task that panics still frees it.
    running: HashMap<tokio::task::Id, HostId>,
    restore_tasks: JoinSet<(HostId, Result<()>)>,
    restore_running: HashMap<tokio::task::Id, HostId>,
}

impl PollTask {
    pub(crate) fn new(
        store: Store,
        lease: watch::Receiver<Lease>,
        network: NetworkSync,
        local_host_id: HostId,
        restore: Arc<dyn HostRestore>,
    ) -> Self {
        let mut task = Self::with_client(store, lease, Arc::new(HttpClient));
        task.network = Some(network);
        task.local_host_id = Some(local_host_id);
        task.restore = Some(restore);
        task
    }

    fn with_client(store: Store, lease: watch::Receiver<Lease>, client: Arc<dyn Client>) -> Self {
        Self {
            instances: InstanceSync::with_source(
                store.clone(),
                LeaseSource::Held(lease.clone()),
                client.clone(),
            ),
            store,
            client,
            lease,
            request_timeout: REQUEST_TIMEOUT,
            network: None,
            local_host_id: None,
            restore: None,
            restores: Arc::default(),
            seeds: Arc::default(),
        }
    }

    /// Runs one sweep at startup and every 30 seconds after that.
    pub(crate) async fn run<F>(self, shutdown: F)
    where
        F: Future<Output = ()>,
    {
        tokio::pin!(shutdown);
        let mut ticker = tokio::time::interval(INTERVAL);
        let image_sync = ImageSync::with_client(
            self.store.clone(),
            LeaseSource::Held(self.lease.clone()),
            Arc::clone(&self.client),
        );
        let mut sweep = Sweep::default();
        // A late sweep must not burst calls at every runner.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => {
                    sweep.image_tasks.abort_all();
                    sweep.restore_tasks.abort_all();
                    return;
                },
                Some(result) = sweep.image_tasks.join_next_with_id(), if !sweep.image_tasks.is_empty() => {
                    finish_image_task(result, &mut sweep.running);
                }
                Some(result) = sweep.restore_tasks.join_next_with_id(), if !sweep.restore_tasks.is_empty() => {
                    self.finish_restore(result, &mut sweep);
                }
                _ = ticker.tick() => {
                    if let Some(network) = &self.network {
                        network.converge_local().await;
                    }
                    match self.tick().await {
                        Ok(hosts) => self.sweep(hosts, &image_sync, &mut sweep).await,
                        Err(error) => tracing::warn!(%error, "runner poll failed"),
                    }
                }
            }
        }
    }

    fn restores(&self) -> std::sync::MutexGuard<'_, RestoreState> {
        self.restores.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Acts on the runners that answered healthy in this tick.
    async fn sweep(
        &self,
        hosts: Vec<(Host, Option<String>)>,
        image_sync: &ImageSync,
        sweep: &mut Sweep,
    ) {
        for (host, boot_id) in hosts {
            // The local machine restores at start-up on its own.
            let remote = self.local_host_id != Some(host.id);
            if remote {
                self.restores().saw_healthy(host.id);
            }
            // The network converges before the image sync starts, because a
            // slow fetch must not hold back a route a guest needs.
            let mut converged = true;
            if let Some(network) = &self.network {
                if network.note_boot(host.id, boot_id.as_deref()).await && remote {
                    self.restores().rebooted(host.id);
                }
                converged = network.converge(&host).await;
            }
            // Healthy and converged: instances may start.
            if let Some(restore) = &self.restore
                && self.restores().try_start(host.id, converged)
            {
                let restore = Arc::clone(restore);
                let host_id = host.id;
                let task = sweep
                    .restore_tasks
                    .spawn(async move { (host_id, restore.restore_host(host_id).await) });
                sweep.restore_running.insert(task.id(), host_id);
            }
            if !sweep.running.values().any(|busy| *busy == host.id) {
                let sync = image_sync.clone();
                let host_id = host.id;
                let task = sweep
                    .image_tasks
                    .spawn(async move { (host_id, sync.sync_host(&host).await) });
                sweep.running.insert(task.id(), host_id);
            }
        }
    }

    /// Frees the host of a finished restore task, also when it panicked.
    fn finish_restore(
        &self,
        result: std::result::Result<
            (tokio::task::Id, (HostId, Result<()>)),
            tokio::task::JoinError,
        >,
        sweep: &mut Sweep,
    ) {
        let (host_id, succeeded) = match result {
            Ok((id, (host_id, outcome))) => {
                sweep.restore_running.remove(&id);
                if let Err(error) = &outcome {
                    tracing::warn!(runner_id = host_id.0, error = %format!("{error:#}"), "runner restore failed");
                }
                (host_id, outcome.is_ok())
            }
            Err(error) => {
                tracing::warn!(%error, "runner restore task failed");
                match sweep.restore_running.remove(&error.id()) {
                    Some(host_id) => (host_id, false),
                    None => return,
                }
            }
        };
        self.restores().finished(host_id, succeeded);
    }

    async fn tick(&self) -> Result<Vec<(Host, Option<String>)>> {
        let mut polls = JoinSet::new();
        for host in self.store.hosts().await? {
            if host.endpoint.is_some() {
                let task = self.clone();
                polls.spawn(async move { task.poll_one(host).await });
            }
        }
        let mut healthy = Vec::new();
        while let Some(result) = polls.join_next().await {
            match result {
                Ok(Ok(Some(polled))) => healthy.push(polled),
                Ok(Ok(None)) => {}
                Ok(Err(error)) => tracing::warn!(%error, "runner observation failed"),
                Err(error) => tracing::warn!(%error, "runner poll task failed"),
            }
        }
        Ok(healthy)
    }

    /// Polls one machine. Returns the refreshed row and boot ID when it
    /// answered healthy.
    async fn poll_one(
        &self,
        host: Host,
    ) -> std::result::Result<Option<(Host, Option<String>)>, bento_store::Error> {
        let before = self
            .store
            .host_observation(host.id)
            .await?
            .map_or(HostHealth::Unknown, |seen| seen.health);
        let PolledHost { seen, boot_id } = self.poll_health(&host).await;
        let healthy = seen.is_ok();
        let after = match seen {
            Ok(seen) => self.store.observe_host(host.id, seen).await?,
            Err(error) => self.store.observe_failure(host.id, error).await?,
        };
        // First contact can fold this entry's row into the controller's own
        // row; the next poll finds that row.
        match self.store.host(host.id).await {
            Ok(_) => {}
            Err(bento_store::Error::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        }
        if before != after {
            // A stable poll stays quiet.
            tracing::info!(
                runner_id = host.id.0,
                runner = %host.name,
                old_health = before.as_str(),
                health = after.as_str(),
                "runner health changed"
            );
        }
        if !healthy {
            return Ok(None);
        }
        // A guest on another machine is not in this machine's libvirt, so
        // only this poll can keep its row true.
        if self.local_host_id != Some(host.id) {
            match self.observe_instances(&host).await {
                Ok(0) => {}
                Ok(count) => {
                    tracing::debug!(runner = %host.name, instances = count, "observed instance states on another machine")
                }
                Err(error) => {
                    tracing::warn!(runner_id = host.id.0, runner = %host.name, error = %format!("{error:#}"), "could not observe instance states")
                }
            }
        }
        Ok(Some((self.store.host(host.id).await?, boot_id)))
    }

    /// Health, then capabilities; either failing makes the poll a failure.
    async fn poll_health(&self, host: &Host) -> PolledHost {
        let endpoint = match endpoint_of(host) {
            Ok(endpoint) => endpoint,
            Err(error) => return PolledHost::failed(error),
        };
        let ask = |op| async {
            let current = self.lease.borrow().clone();
            send(
                self.client.as_ref(),
                endpoint,
                host,
                &current,
                op,
                None,
                self.request_timeout,
            )
            .await
        };
        let health = match ask(Operation::Health).await {
            Ok(Reply::Health(health)) => health,
            Ok(reply) => return PolledHost::failed(wrong_reply("health", reply)),
            Err(error) => return PolledHost::failed(error),
        };
        let capabilities = match ask(Operation::Capabilities).await {
            Ok(Reply::Capabilities(capabilities)) => capabilities,
            Ok(reply) => return PolledHost::failed(wrong_reply("capabilities", reply)),
            Err(error) => return PolledHost::failed(error),
        };
        PolledHost {
            seen: Ok(HostSeen {
                machine_id: health.machine_id,
                accepted_epoch: health.accepted_epoch,
                arch: Some(capabilities.arch),
                cpu_count: Some(capabilities.cpu_count),
                memory_total_mib: Some(capabilities.memory_total_mib),
                storage_total_gib: Some(capabilities.storage_total_gib),
                storage_available_gib: Some(capabilities.storage_available_gib),
                hypervisor_version: Some(capabilities.hypervisor_version),
            }),
            boot_id: health.boot_id,
        }
    }

    /// Records the observed state of the instances one machine runs, and
    /// finishes their first boot. It touches only the rows that machine
    /// holds. A machine that holds none is not asked.
    async fn observe_instances(&self, host: &Host) -> Result<usize> {
        let rows = self.store.instances_on_host(host.id).await?;
        if rows.is_empty() {
            return Ok(0);
        }
        let reply = self.instances.read(host, Operation::Inventory).await;
        let inventory = match reply {
            Ok(Reply::Inventory(inventory)) => inventory,
            Ok(other) => return Err(wrong_reply("inventory", other).into()),
            Err(error) => {
                // The settle clock restarts after a failed poll.
                self.seeds
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&host.id);
                return Err(error);
            }
        };
        let seen: HashMap<InstanceId, (bento_types::State, bool)> = inventory
            .domains
            .into_iter()
            .map(|domain| (domain.uuid, (domain.state, domain.seed_present)))
            .collect();
        let restoring = self.restores().is_running(host.id);

        // The same decision as the poll of this machine makes, so a row moves
        // by the same rules wherever its domain is.
        let states: HashMap<_, _> = rows
            .iter()
            .filter_map(|row| {
                let domain = seen.get(&row.uuid).map(|(state, _)| *state);
                let next = bento_lifecycle::poll_observation(row.state, domain, restoring)?;
                (next != row.state).then_some((row.uuid, next))
            })
            .collect();
        let changed = states.len();
        self.store.update_observed_states(states).await?;
        self.finish_first_boots(host, &rows, &seen).await;
        Ok(changed)
    }

    /// Removes the seed of each instance that has run for the settle time. A failure is retried on the next poll.
    async fn finish_first_boots(
        &self,
        host: &Host,
        rows: &[bento_types::Instance],
        seen: &HashMap<InstanceId, (bento_types::State, bool)>,
    ) {
        let polled = rows
            .iter()
            .filter(|row| row.state != bento_types::State::Provisioning)
            .map(|row| {
                let (state, seed) = seen
                    .get(&row.uuid)
                    .copied()
                    .unwrap_or((bento_types::State::Stopped, false));
                (row.uuid, state == bento_types::State::Running, seed)
            });
        let due = self
            .seeds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(host.id)
            .or_default()
            .observe(polled, Instant::now());
        for uuid in due {
            if let Err(error) = self.remove_seed(host, uuid).await {
                tracing::warn!(runner = %host.name, instance = %uuid, error = %format!("{error:#}"), "first boot cleanup failed; retry next poll");
            }
        }
    }

    async fn remove_seed(&self, host: &Host, uuid: InstanceId) -> Result<()> {
        let Some(network) = &self.network else {
            return Ok(());
        };
        // Read the row again: a resize since the poll must not be undone.
        let instance = self.store.instance(uuid).await?;
        if instance.state == bento_types::State::Provisioning {
            return Ok(());
        }
        let owner = self.store.user_by_id(instance.owner_id).await?;
        let request = bento_runner::RedefineRequest {
            instance: bento_runner::InstanceRef {
                uuid,
                name: instance.name.clone(),
            },
            previous_name: None,
            vcpu: instance.vcpu,
            memory_mib: instance.memory_mib,
            nested: instance.nested,
            ksm: instance.ksm,
            network: crate::adapters::user_network(network.plan, owner.subnet)?.name,
            mac: instance.mac,
            arch: instance.arch,
        };
        self.instances.remove_seed(host, request).await?;
        tracing::info!(runner = %host.name, instance = %instance.name, "first boot complete: seed removed");
        Ok(())
    }
}

/// What one health and capability poll of a machine found.
struct PolledHost {
    /// What it said, or why it said nothing.
    seen: std::result::Result<HostSeen, String>,
    /// `None` when the runner did not answer or reports none.
    boot_id: Option<String>,
}

impl PolledHost {
    fn failed(error: impl std::fmt::Display) -> Self {
        Self {
            seen: Err(error.to_string()),
            boot_id: None,
        }
    }
}

async fn send(
    client: &dyn Client,
    endpoint: &str,
    host: &Host,
    lease: &Lease,
    op: Operation,
    object: Option<ObjectFence>,
    request_timeout: Duration,
) -> Result<Reply, CallError> {
    let envelope = Envelope {
        protocol_version: PROTOCOL_VERSION,
        target_machine_id: host.machine_id.clone(),
        epoch: lease.epoch,
        holder_id: lease.holder_id.clone(),
        lease_expires_at: lease.expires_at,
        sent_at: time::OffsetDateTime::now_utc(),
        request_id: bento_types::InstanceId::random().to_string(),
        object,
        op,
    };
    match tokio::time::timeout(request_timeout, client.call(endpoint, envelope)).await {
        Ok(result) => Ok(result?),
        Err(_) => Err(CallError::TimedOut(request_timeout)),
    }
}

/// Frees the host of a finished image task, also when the task panicked or
/// was cancelled. A host left in `running` would never sync again.
fn finish_image_task(
    result: std::result::Result<(tokio::task::Id, (HostId, Result<()>)), tokio::task::JoinError>,
    running: &mut HashMap<tokio::task::Id, HostId>,
) {
    match result {
        Ok((id, (host_id, outcome))) => {
            running.remove(&id);
            if let Err(error) = outcome {
                tracing::warn!(runner_id = host_id.0, error = %format!("{error:#}"), "runner image sync stopped");
            }
        }
        Err(error) => {
            running.remove(&error.id());
            tracing::warn!(%error, "runner image sync task failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bento_runner::{Capabilities, Health};
    use bento_types::UserId;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use time::OffsetDateTime;

    const MACHINE_ID: &str = "167eeb6836c44115aa084e7780e4328c";
    const ENDPOINT: &str = "http://10.0.0.97:10443";
    const UNDERLAY: &str = "10.0.0.97";

    struct FakeClient {
        replies: Mutex<VecDeque<Result<Reply, ClientError>>>,
        calls: Mutex<Vec<(String, Envelope)>>,
    }

    impl FakeClient {
        fn new(replies: Vec<Result<Reply, ClientError>>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl Client for FakeClient {
        async fn call(&self, endpoint: &str, envelope: Envelope) -> Result<Reply, ClientError> {
            self.calls
                .lock()
                .expect("fake calls")
                .push((endpoint.to_owned(), envelope));
            self.replies
                .lock()
                .expect("fake replies")
                .pop_front()
                .expect("one fake reply for each call")
        }
    }

    fn down() -> ClientError {
        ClientError::UnexpectedStatus {
            status: reqwest::StatusCode::BAD_GATEWAY,
            body: "connection refused".into(),
        }
    }

    fn health() -> Reply {
        Reply::Health(Health {
            protocol_version: PROTOCOL_VERSION,
            machine_id: MACHINE_ID.into(),
            hostname: "runner-a.example.org".into(),
            accepted_epoch: 6,
            boot_id: Some("boot-1".into()),
        })
    }

    fn capabilities() -> Reply {
        Reply::Capabilities(Capabilities {
            arch: bento_types::Arch::Aarch64,
            cpu_count: 8,
            memory_total_mib: 7549,
            storage_total_gib: 164,
            storage_available_gib: 153,
            hypervisor_version: "libvirt local RPC".into(),
        })
    }

    fn lease() -> watch::Receiver<Lease> {
        let (_, receiver) = watch::channel(Lease {
            holder_id: "controller-a".into(),
            epoch: 7,
            expires_at: OffsetDateTime::now_utc() + Duration::from_secs(60),
        });
        receiver
    }

    async fn store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("bento.db"))
            .await
            .unwrap();
        (directory, store)
    }

    #[tokio::test]
    async fn an_action_on_a_missing_remote_domain_is_domain_not_found() {
        // `rm` of a row whose domain is already gone must succeed on a
        // runner as it does locally. It failed with a plain operation
        // error, so such a row could not be removed.
        let (_directory, store) = store().await;
        let host = store
            .register_runner("runner-a.example.org", ENDPOINT, UNDERLAY)
            .await
            .unwrap();
        let client = Arc::new(FakeClient::new(vec![Ok(Reply::Inventory(
            bento_runner::Inventory { domains: vec![] },
        ))]));
        let sync = InstanceSync {
            client: client.clone(),
            lease: LeaseSource::Held(lease()),
            store: store.clone(),
            request_timeout: REQUEST_TIMEOUT,
        };
        let hypervisor = RunnerHypervisor::new(sync, host);

        let error = bento_hypervisor::Hypervisor::start(
            &hypervisor,
            "gone",
            crate::test_fixtures::test_uuid("gone"),
        )
        .await
        .unwrap_err();

        assert!(
            matches!(error, bento_hypervisor::Error::DomainNotFound(ref name) if name == "gone"),
            "{error:?}"
        );
        // Only the inventory read went out; nothing was sent to start.
        assert_eq!(client.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_remote_remove_never_names_another_guest_with_the_same_name() {
        let (_directory, store) = store().await;
        let host = store
            .register_runner("runner-a.example.org", ENDPOINT, UNDERLAY)
            .await
            .unwrap();
        // The machine runs a newer `web`; the row removed is an older one.
        let client = Arc::new(FakeClient::new(vec![
            Ok(Reply::Inventory(bento_runner::Inventory {
                domains: vec![web_domain(bento_types::State::Running)],
            })),
            Ok(Reply::Changed {
                state: bento_types::State::Stopped,
            }),
        ]));
        let sync = InstanceSync {
            client: client.clone(),
            lease: LeaseSource::Held(lease()),
            store: store.clone(),
            request_timeout: REQUEST_TIMEOUT,
        };
        let hypervisor = RunnerHypervisor::new(sync, host);
        let older = bento_types::InstanceId::from_u128(0xdead);

        bento_hypervisor::Hypervisor::remove(&hypervisor, "web", older)
            .await
            .unwrap();

        let calls = client.calls.lock().unwrap();
        assert!(matches!(
            &calls[1].1.op,
            Operation::RemoveInstance { instance }
                if instance.uuid == older && instance.name != "web"
        ));
    }

    /// A row for `web` on `host_id`, with the rows it needs.
    async fn seed_instance(store: &Store, host_id: HostId) {
        use bento_types::{DesiredState, Instance, State, Visibility};
        let plan = bento_network::Plan::new("10.100.0.0/16").unwrap();
        let user = store
            .register_user("amber", "amber@example.org", None, plan.range())
            .await
            .unwrap();
        crate::test_fixtures::seed_image(store, host_id).await;
        store
            .create_instance(
                Instance {
                    uuid: crate::test_fixtures::test_uuid("web"),
                    name: "web".into(),
                    owner_id: user.id,
                    host_id,
                    image_name: "debian-13".into(),
                    base_checksum: crate::test_fixtures::seeded_checksum(),
                    arch: crate::test_fixtures::host_arch(),
                    state: State::Stopped,
                    desired_state: DesiredState::Stopped,
                    hardware: bento_types::HardwareState::Current,
                    address: "10.100.0.2".parse().unwrap(),
                    mac: "52:54:00:00:00:01".parse().unwrap(),
                    vcpu: 2,
                    memory_mib: 2048,
                    disk_gib: 20,
                    nested: false,
                    ksm: true,
                    http_port: 0,
                    visibility: Visibility::Off,
                    created_at: OffsetDateTime::now_utc(),
                    last_seen_at: None,
                    slot: None,
                },
                Duration::from_secs(1),
                bento_types::Capacity::unbounded(),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_remove_with_no_domain_still_reaches_the_runner_to_delete_files() {
        // An earlier remove may have undefined the domain and stopped
        // before the unlink. The row is still there, so the retry must
        // reach the runner.
        let (_directory, store) = store().await;
        let host = store
            .register_runner("runner-a.example.org", ENDPOINT, UNDERLAY)
            .await
            .unwrap();
        seed_instance(&store, host.id).await;
        let client = Arc::new(FakeClient::new(vec![
            Ok(Reply::Inventory(bento_runner::Inventory {
                domains: vec![],
            })),
            Ok(Reply::Changed {
                state: bento_types::State::Stopped,
            }),
        ]));
        let sync = InstanceSync {
            client: client.clone(),
            lease: LeaseSource::Held(lease()),
            store: store.clone(),
            request_timeout: REQUEST_TIMEOUT,
        };
        let hypervisor = RunnerHypervisor::new(sync, host);

        bento_hypervisor::Hypervisor::remove(
            &hypervisor,
            "web",
            crate::test_fixtures::test_uuid("web"),
        )
        .await
        .unwrap();

        let calls = client.calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "the remove went out after the inventory");
        assert!(matches!(
            &calls[1].1.op,
            Operation::RemoveInstance { instance } if instance.uuid == crate::test_fixtures::test_uuid("web")
        ));
    }

    async fn observe_with_domain(
        restoring: bool,
        domains: Vec<bento_runner::protocol::Domain>,
    ) -> bento_types::State {
        let (_directory, store) = store().await;
        let host = store
            .register_runner("runner-a.example.org", ENDPOINT, UNDERLAY)
            .await
            .unwrap();
        seed_instance(&store, host.id).await;
        store
            .set_observed_state(
                crate::test_fixtures::test_uuid("web"),
                bento_types::State::Starting,
            )
            .await
            .unwrap();
        let client = Arc::new(FakeClient::new(vec![Ok(Reply::Inventory(
            bento_runner::Inventory { domains },
        ))]));
        let task = PollTask::with_client(store.clone(), lease(), client);
        if restoring {
            task.restores().saw_healthy(host.id);
            assert!(task.restores().try_start(host.id, true));
        }
        task.observe_instances(&host).await.unwrap();
        store
            .instance(crate::test_fixtures::test_uuid("web"))
            .await
            .unwrap()
            .state
    }

    fn web_domain(state: bento_types::State) -> bento_runner::protocol::Domain {
        bento_runner::protocol::Domain {
            uuid: crate::test_fixtures::test_uuid("web"),
            name: "web".into(),
            state,
            seed_present: false,
        }
    }

    #[tokio::test]
    async fn a_restore_keeps_starting_for_a_shut_off_domain() {
        // `restore_host` writes `starting` before each start. The poll
        // must not turn it back into `stopped`.
        let state = observe_with_domain(true, vec![web_domain(bento_types::State::Stopped)]).await;
        assert_eq!(state, bento_types::State::Starting);
    }

    #[tokio::test]
    async fn without_a_restore_a_shut_off_domain_reads_stopped() {
        let state = observe_with_domain(false, vec![web_domain(bento_types::State::Stopped)]).await;
        assert_eq!(state, bento_types::State::Stopped);
    }

    #[tokio::test]
    async fn a_restore_still_corrects_a_starting_row_with_no_domain() {
        let state = observe_with_domain(true, vec![]).await;
        assert_eq!(state, bento_types::State::Stopped);
    }

    #[tokio::test]
    async fn a_successful_poll_records_health_and_capabilities() {
        let (_directory, store) = store().await;
        let host = store
            .register_runner("runner-a.example.org", ENDPOINT, UNDERLAY)
            .await
            .unwrap();
        let client = Arc::new(FakeClient::new(vec![Ok(health()), Ok(capabilities())]));
        let task = PollTask::with_client(store.clone(), lease(), client.clone());

        task.tick().await.unwrap();

        let observed = store.host_observation(host.id).await.unwrap().unwrap();
        assert_eq!(observed.health, HostHealth::Ok);
        assert_eq!(observed.accepted_epoch, 6);
        assert_eq!(observed.arch, Some(bento_types::Arch::Aarch64));
        assert_eq!(observed.cpu_count, Some(8));
        assert_eq!(observed.memory_total_mib, Some(7549));
        assert_eq!(observed.storage_total_gib, Some(164));
        assert_eq!(observed.storage_available_gib, Some(153));
        assert_eq!(
            observed.hypervisor_version.as_deref(),
            Some("libvirt local RPC")
        );
        assert_eq!(
            store.host(host.id).await.unwrap().machine_id.as_deref(),
            Some(MACHINE_ID)
        );

        let calls = client.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|(endpoint, _)| endpoint == ENDPOINT));
        assert!(
            calls
                .iter()
                .all(|(_, call)| call.protocol_version == PROTOCOL_VERSION)
        );
        assert!(
            calls
                .iter()
                .all(|(_, call)| call.target_machine_id.is_none())
        );
        assert!(calls.iter().all(|(_, call)| call.epoch == 7));
        assert!(
            calls
                .iter()
                .all(|(_, call)| call.holder_id == "controller-a")
        );
        assert_ne!(calls[0].1.request_id, calls[1].1.request_id);
        assert_eq!(calls[0].1.op, Operation::Health);
        assert_eq!(calls[1].1.op, Operation::Capabilities);
    }

    fn provision_spec(host_id: HostId) -> bento_lifecycle::ProvisionSpec {
        bento_lifecycle::ProvisionSpec {
            host_id,
            instance: bento_types::Instance {
                uuid: "11111111-2222-4333-8444-555555555555".parse().unwrap(),
                name: "web".into(),
                owner_id: UserId(1),
                host_id,
                image_name: "debian-13".into(),
                base_checksum: crate::test_fixtures::seeded_checksum(),
                arch: crate::test_fixtures::host_arch(),
                state: bento_types::State::Stopped,
                desired_state: bento_types::DesiredState::Running,
                hardware: bento_types::HardwareState::Current,
                address: "10.100.0.129".parse().unwrap(),
                mac: "52:54:00:00:00:01".parse().unwrap(),
                vcpu: 2,
                memory_mib: 2048,
                disk_gib: 20,
                nested: false,
                ksm: true,
                http_port: 0,
                visibility: bento_types::Visibility::Off,
                created_at: time::OffsetDateTime::UNIX_EPOCH,
                last_seen_at: None,
                slot: Some(bento_types::SlotNumber(1)),
            },
            network: "bento-user-0".into(),
            seed: bento_cloudinit::Seed {
                instance_id: "11111111-2222-4333-8444-555555555555".parse().unwrap(),
                hostname: "web".into(),
                user_name: "bento".into(),
                authorized_keys: vec!["ssh-ed25519 AAAA owner@example.org".into()],
                mac: "52:54:00:00:00:01".parse().unwrap(),
                address_cidr: "10.100.0.129/24".parse().unwrap(),
                gateway: "10.100.0.1".parse().unwrap(),
                dns: "1.1.1.1".parse().unwrap(),
            },
            start: true,
        }
    }

    #[tokio::test]
    async fn a_provision_carries_facts_and_never_a_path() {
        // The machine renders its own paths from its own configuration. What travels is the identity, the image
        // version, the size, the network, and the seed.
        let (_directory, store) = store().await;
        let host = store
            .register_runner("runner-a.example.org", ENDPOINT, UNDERLAY)
            .await
            .unwrap();
        store
            .observe_host(
                host.id,
                HostSeen {
                    machine_id: "167eeb6836c44115aa084e7780e4328c".into(),
                    ..HostSeen::default()
                },
            )
            .await
            .unwrap();
        let host = store.host(host.id).await.unwrap();
        let client = Arc::new(FakeClient::new(vec![Ok(Reply::Provisioned {
            state: bento_types::State::Running,
        })]));
        let sync = InstanceSync {
            client: client.clone(),
            lease: LeaseSource::Held(lease()),
            store: store.clone(),
            request_timeout: REQUEST_TIMEOUT,
        };

        let state = sync
            .provision(&host, &provision_spec(host.id))
            .await
            .unwrap();
        assert_eq!(state, bento_types::State::Running);

        let calls = client.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (endpoint, envelope) = &calls[0];
        assert_eq!(endpoint, ENDPOINT);
        // Addressed to the machine, fenced by the object it changes.
        assert_eq!(
            envelope.target_machine_id.as_deref(),
            Some("167eeb6836c44115aa084e7780e4328c")
        );
        let object = envelope.object.as_ref().expect("a change names its object");
        assert_eq!(object.object_id, "11111111-2222-4333-8444-555555555555");

        let Operation::ProvisionInstance { provision } = &envelope.op else {
            panic!("wrong operation: {:?}", envelope.op);
        };
        assert_eq!(provision.instance.name, "web");
        assert_eq!(
            provision.base_checksum,
            crate::test_fixtures::seeded_checksum()
        );
        assert_eq!(provision.disk_gib, 20);
        assert_eq!(provision.network, "bento-user-0");
        assert_eq!(provision.seed.address_cidr.to_string(), "10.100.0.129/24");
        assert!(provision.start);

        // Nothing in the request names a path on the far machine.
        let text = serde_json::to_string(&envelope.op).unwrap();
        assert!(
            !text.contains("/var/lib") && !text.contains(".qcow2") && !text.contains(".iso"),
            "the request carries a path: {text}"
        );
    }

    #[tokio::test]
    async fn a_copy_names_its_source_and_a_discard_asks_without_looking() {
        let (_directory, store) = store().await;
        let host = store
            .register_runner("runner-a.example.org", ENDPOINT, UNDERLAY)
            .await
            .unwrap();
        store
            .observe_host(
                host.id,
                HostSeen {
                    machine_id: MACHINE_ID.into(),
                    ..HostSeen::default()
                },
            )
            .await
            .unwrap();
        let host = store.host(host.id).await.unwrap();
        let client = Arc::new(FakeClient::new(vec![
            Ok(Reply::Provisioned {
                state: bento_types::State::Running,
            }),
            Ok(Reply::Changed {
                state: bento_types::State::Stopped,
            }),
        ]));
        let sync = InstanceSync {
            client: client.clone(),
            lease: LeaseSource::Held(lease()),
            store: store.clone(),
            request_timeout: REQUEST_TIMEOUT,
        };
        let provision = provision_spec(host.id);
        let clone = provision.instance.clone();
        let source = bento_types::Instance {
            uuid: crate::test_fixtures::test_uuid("source"),
            name: "source".into(),
            disk_gib: 10,
            ..clone.clone()
        };
        let source_uuid = source.uuid;

        let spec = bento_lifecycle::CopySpec { provision, source };
        sync.copy(&host, &spec).await.unwrap();
        // No inventory is read first: a build that still runs lists nothing.
        sync.discard(&host, &clone).await.unwrap();

        let calls = client.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let Operation::CopyInstance { copy } = &calls[0].1.op else {
            panic!("wrong operation: {:?}", calls[0].1.op);
        };
        assert_eq!(copy.source.uuid, source_uuid);
        assert_eq!(copy.provision.instance.uuid, clone.uuid);
        assert!(copy.grow, "20 GiB from 10 GiB");
        let text = serde_json::to_string(copy).unwrap();
        assert!(!text.contains(".qcow2") && !text.contains(".iso"), "{text}");
        assert!(matches!(
            &calls[1].1.op,
            Operation::RemoveInstance { instance } if instance.uuid == clone.uuid
        ));
        // Both are fenced on the new instance, and the remove is the newer.
        let objects = calls
            .iter()
            .map(|(_, call)| call.object.clone().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(objects[0].object_id, clone.uuid.to_string());
        assert_eq!(objects[1].object_id, clone.uuid.to_string());
        assert!(objects[0].generation < objects[1].generation);
    }

    #[tokio::test]
    async fn two_processes_never_send_one_generation_for_one_instance() {
        // `serve` and the SSH frontend both change instances, under the
        // one lease the controller holds. A runner refuses two orders
        // that claim one generation but want different things, because it
        // cannot tell which is right. Counting in
        // memory would make both processes start at one and collide on
        // their first order for the same instance.
        let (_directory, store) = store().await;
        let host = store
            .register_runner("runner-a.example.org", ENDPOINT, UNDERLAY)
            .await
            .unwrap();
        store
            .observe_host(
                host.id,
                HostSeen {
                    machine_id: "167eeb6836c44115aa084e7780e4328c".into(),
                    ..HostSeen::default()
                },
            )
            .await
            .unwrap();
        let host = store.host(host.id).await.unwrap();
        // The controller takes the lease. The frontend reads that row
        // rather than taking a second one.
        let held = store
            .acquire_lease("the-controller", Duration::from_secs(30))
            .await
            .unwrap();
        let (_sender, held) = watch::channel(held);

        // The controller, which holds the lease.
        let serve_client = Arc::new(FakeClient::new(vec![Ok(Reply::Changed {
            state: bento_types::State::Stopped,
        })]));
        let serve = InstanceSync {
            client: serve_client.clone(),
            lease: LeaseSource::Held(held),
            store: store.clone(),
            request_timeout: REQUEST_TIMEOUT,
        };
        // The SSH frontend, which reads the lease rather than holding it.
        let frontend_client = Arc::new(FakeClient::new(vec![Ok(Reply::Changed {
            state: bento_types::State::Running,
        })]));
        let frontend = InstanceSync::following(store.clone());
        let frontend = InstanceSync {
            client: frontend_client.clone(),
            ..frontend
        };

        let instance = bento_runner::InstanceRef {
            uuid: "11111111-2222-4333-8444-555555555555".parse().unwrap(),
            name: "web".into(),
        };
        // A stop from the dashboard, then a start from the SSH frontend.
        serve
            .change(
                &host,
                Operation::StopInstance {
                    instance: instance.clone(),
                },
            )
            .await
            .unwrap();
        frontend
            .change(&host, Operation::StartInstance { instance })
            .await
            .unwrap();

        let first = serve_client.calls.lock().unwrap()[0]
            .1
            .object
            .clone()
            .expect("a change names its object");
        let second = frontend_client.calls.lock().unwrap()[0]
            .1
            .object
            .clone()
            .expect("a change names its object");
        assert_eq!(first.object_id, second.object_id);
        assert_ne!(
            first.digest, second.digest,
            "a stop and a start must not look alike"
        );
        assert!(
            second.generation > first.generation,
            "the frontend reused generation {} that the controller already sent; \
             the runner would refuse it as a conflict",
            first.generation
        );
    }

    #[tokio::test]
    async fn a_provision_to_a_machine_that_has_not_reported_its_identity_is_refused() {
        // Addressing a change to a machine the controller cannot name
        // would let it act on the wrong one.
        let (_directory, store) = store().await;
        let host = store
            .register_runner("runner-a.example.org", ENDPOINT, UNDERLAY)
            .await
            .unwrap();
        let client = Arc::new(FakeClient::new(vec![]));
        let sync = InstanceSync {
            client: client.clone(),
            lease: LeaseSource::Held(lease()),
            store: store.clone(),
            request_timeout: REQUEST_TIMEOUT,
        };

        let error = sync
            .provision(&host, &provision_spec(host.id))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("identity"), "{error}");
        assert!(client.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_machine_with_no_instances_is_not_asked_about_them() {
        // A new machine is polled for health long before it runs
        // anything. Asking it for an inventory would be a call with one
        // possible answer.
        let (_directory, store) = store().await;
        let host = store
            .register_runner("runner-a.example.org", ENDPOINT, UNDERLAY)
            .await
            .unwrap();
        let client = Arc::new(FakeClient::new(vec![]));

        let task = PollTask::with_client(store.clone(), lease(), client.clone());
        let changed = task.observe_instances(&host).await.unwrap();

        assert_eq!(changed, 0);
        assert!(
            client.calls.lock().unwrap().is_empty(),
            "a machine holding nothing was asked for an inventory"
        );
    }

    #[tokio::test]
    async fn a_failed_poll_records_an_error_and_keeps_last_known_figures() {
        let (_directory, store) = store().await;
        let host = store
            .register_runner("runner-a.example.org", ENDPOINT, UNDERLAY)
            .await
            .unwrap();
        let client = Arc::new(FakeClient::new(vec![
            Ok(health()),
            Ok(capabilities()),
            Err(down()),
        ]));
        let task = PollTask::with_client(store.clone(), lease(), client);
        task.tick().await.unwrap();
        let well = store.host_observation(host.id).await.unwrap().unwrap();

        task.tick().await.unwrap();

        let failed = store.host_observation(host.id).await.unwrap().unwrap();
        assert_eq!(failed.health, HostHealth::Unreachable);
        assert_eq!(failed.arch, well.arch);
        assert_eq!(failed.cpu_count, well.cpu_count);
        assert_eq!(failed.memory_total_mib, well.memory_total_mib);
        assert_eq!(failed.storage_total_gib, well.storage_total_gib);
        assert_eq!(failed.storage_available_gib, well.storage_available_gib);
        assert_eq!(failed.hypervisor_version, well.hypervisor_version);
        assert_eq!(failed.last_contact_at, well.last_contact_at);
        assert_eq!(
            failed.last_error.as_deref(),
            Some("runner answered HTTP 502 Bad Gateway: connection refused")
        );
    }

    /// A runner of `arch` that has reported its identity.
    async fn observed_runner(store: &Store, arch: bento_types::Arch) -> Host {
        let pending = store
            .register_runner("runner-a.example.org", ENDPOINT, UNDERLAY)
            .await
            .unwrap();
        store
            .observe_host(
                pending.id,
                HostSeen {
                    machine_id: MACHINE_ID.into(),
                    arch: Some(arch),
                    ..HostSeen::default()
                },
            )
            .await
            .unwrap();
        store.host(pending.id).await.unwrap()
    }

    fn debian(sources: &[(bento_types::Arch, &str)]) -> Image {
        Image {
            name: "debian-13".into(),
            sources: sources
                .iter()
                .map(|(arch, url)| bento_types::ImageSource {
                    arch: *arch,
                    url: (*url).into(),
                    pinned: None,
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn image_sync_asks_for_the_runners_own_architecture_and_records_the_answer() {
        use bento_types::Arch;
        let (_directory, store) = store().await;
        let host = observed_runner(&store, Arch::Aarch64).await;
        store
            .sync_allowlist(vec![debian(&[
                (
                    Arch::X86_64,
                    "https://images.example.org/debian-13-amd64.qcow2",
                ),
                (
                    Arch::Aarch64,
                    "https://images.example.org/debian-13-arm64.qcow2",
                ),
            ])])
            .await
            .unwrap();
        let checksum = bento_types::Checksum::filled(0xf5);
        let client = Arc::new(FakeClient::new(vec![Ok(Reply::ImageReady {
            name: "debian-13".into(),
            arch: Arch::Aarch64,
            checksum: checksum.clone(),
            already_present: false,
            size: 734_003_200,
            virtual_size: Some(3 << 30),
        })]));
        let sync =
            ImageSync::with_client(store.clone(), LeaseSource::Held(lease()), client.clone());
        let image = store.image("debian-13").await.unwrap();

        let reported = sync.ensure(&host, &image, None).await.unwrap().unwrap();

        assert_eq!(reported.checksum, checksum);
        let current = store
            .host_current_version(host.id, "debian-13")
            .await
            .unwrap()
            .unwrap();
        assert_eq!((current.checksum, current.arch), (checksum, Arch::Aarch64));
        assert_eq!(current.virtual_size, Some(3 << 30));
        let calls = client.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let envelope = &calls[0].1;
        assert_eq!(envelope.target_machine_id.as_deref(), Some(MACHINE_ID));
        let fence = envelope.object.as_ref().expect("image work is fenced");
        assert_eq!(fence.object_id, "debian-13");
        assert!(fence.generation > 0);
        assert!(fence.digest.starts_with("sha256-"));
        assert!(matches!(
            &envelope.op,
            Operation::EnsureImage { image }
                if image.name == "debian-13"
                    && image.arch == Arch::Aarch64
                    && image.url.ends_with("arm64.qcow2")
                    && image.have.is_none()
        ));
    }

    #[tokio::test]
    async fn image_sync_skips_an_image_with_no_source_for_the_runners_architecture() {
        use bento_types::Arch;
        let (_directory, store) = store().await;
        let host = observed_runner(&store, Arch::Aarch64).await;
        store
            .sync_allowlist(vec![debian(&[(
                Arch::X86_64,
                "https://images.example.org/debian-13-amd64.qcow2",
            )])])
            .await
            .unwrap();
        let client = Arc::new(FakeClient::new(Vec::new()));
        let sync =
            ImageSync::with_client(store.clone(), LeaseSource::Held(lease()), client.clone());
        let image = store.image("debian-13").await.unwrap();

        assert!(sync.ensure(&host, &image, None).await.unwrap().is_none());
        assert!(client.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_panicked_image_task_frees_its_host() {
        let mut tasks: JoinSet<(HostId, Result<()>)> = JoinSet::new();
        let mut running = HashMap::new();
        let task = tasks.spawn(async { panic!("image sync broke") });
        running.insert(task.id(), HostId(7));

        let result = tasks.join_next_with_id().await.unwrap();
        assert!(result.is_err());
        finish_image_task(result, &mut running);

        assert!(running.is_empty(), "the host must be free again");
    }

    #[tokio::test]
    async fn a_settled_first_boot_sends_remove_seed_and_a_fresh_one_does_not() {
        use bento_lifecycle::first_boot::{FirstBoot, SETTLE};
        let (_directory, store) = store().await;
        let host = store
            .register_runner("runner-a.example.org", ENDPOINT, UNDERLAY)
            .await
            .unwrap();
        seed_instance(&store, host.id).await;
        let uuid = crate::test_fixtures::test_uuid("web");
        store
            .set_observed_state(uuid, bento_types::State::Running)
            .await
            .unwrap();
        let domain = |seed_present| bento_runner::Domain {
            uuid,
            name: "web".into(),
            state: bento_types::State::Running,
            seed_present,
        };
        let inventory = |seed_present| {
            Ok(Reply::Inventory(bento_runner::Inventory {
                domains: vec![domain(seed_present)],
            }))
        };
        let client = Arc::new(FakeClient::new(vec![
            inventory(true),
            Ok(Reply::Changed {
                state: bento_types::State::Running,
            }),
            inventory(false),
        ]));
        let mut task = PollTask::with_client(store.clone(), lease(), client.clone());
        task.network = Some(NetworkSync::new(
            store.clone(),
            lease(),
            bento_network::Plan::new("10.100.0.0/16").unwrap(),
            bento_network::PortRange {
                from: 3000,
                to: 9999,
            },
            host.id,
        ));
        let settled = Instant::now().checked_sub(SETTLE).unwrap();
        task.seeds
            .lock()
            .unwrap()
            .entry(host.id)
            .or_default()
            .insert(uuid, FirstBoot::Waiting { since: settled });

        task.observe_instances(&host).await.unwrap();

        {
            let calls = client.calls.lock().unwrap();
            assert_eq!(calls.len(), 2, "inventory, then the cleanup");
            let Operation::RemoveSeed { redefine } = &calls[1].1.op else {
                panic!("wrong operation: {:?}", calls[1].1.op);
            };
            assert_eq!(redefine.instance.uuid, uuid);
            assert_eq!(redefine.network, "bento-user-0");
        }

        // Once the seed is gone the next poll sends nothing.
        task.observe_instances(&host).await.unwrap();
        assert_eq!(client.calls.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn collection_asks_the_runner_to_delete_a_version_that_is_no_longer_current() {
        let (_directory, store) = store().await;
        let host = observed_runner(&store, bento_types::Arch::Aarch64).await;
        store
            .sync_allowlist(vec![debian(&[(
                bento_types::Arch::Aarch64,
                "https://images.example.org/a.qcow2",
            )])])
            .await
            .unwrap();
        let old = Checksum::filled(0xaa);
        let new = Checksum::filled(0xbb);
        for (checksum, current) in [(&old, false), (&new, true)] {
            store
                .record_host_image(
                    host.id,
                    ImageVersion {
                        checksum: checksum.clone(),
                        image_name: "debian-13".into(),
                        arch: bento_types::Arch::Aarch64,
                        size: 1,
                        virtual_size: None,
                        fetched_at: OffsetDateTime::now_utc(),
                    },
                    current,
                )
                .await
                .unwrap();
        }
        let client = Arc::new(FakeClient::new(vec![Ok(Reply::ImageReleased {
            checksum: old.clone(),
            deleted: true,
        })]));
        let sync =
            ImageSync::with_client(store.clone(), LeaseSource::Held(lease()), client.clone());

        sync.collect(&host).await.unwrap();

        {
            let calls = client.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert!(
                matches!(&calls[0].1.op, Operation::ReleaseImage { checksum } if *checksum == old)
            );
        }
        assert!(
            store
                .unused_image_versions(host.id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .host_current_version(host.id, "debian-13")
                .await
                .unwrap()
                .is_some(),
            "the current version stays"
        );
    }

    #[tokio::test]
    async fn an_image_sync_speaks_under_a_lease_that_serve_holds() {
        use bento_types::Arch;
        let (_directory, store) = store().await;
        let host = observed_runner(&store, Arch::Aarch64).await;
        store
            .sync_allowlist(vec![debian(&[(
                Arch::Aarch64,
                "https://images.example.org/a.qcow2",
            )])])
            .await
            .unwrap();
        let held = store
            .acquire_lease("the-controller", Duration::from_secs(60))
            .await
            .unwrap();
        let client = Arc::new(FakeClient::new(vec![Ok(Reply::ImageReady {
            name: "debian-13".into(),
            arch: Arch::Aarch64,
            checksum: Checksum::filled(1),
            already_present: false,
            size: 1,
            virtual_size: None,
        })]));
        let sync = ImageSync::with_client(
            store.clone(),
            LeaseSource::Current(store.clone()),
            client.clone(),
        );
        let image = store.images().await.unwrap().remove(0);

        sync.ensure(&host, &image, None).await.unwrap();

        let calls = client.calls.lock().unwrap();
        assert_eq!(
            calls[0].1.epoch, held.epoch,
            "the epoch of the running controller"
        );
        assert_eq!(calls[0].1.holder_id, "the-controller");
    }
}
