//! The controller view of runner health (MULTI-NODE 11.2, 20).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use bento_runner::{Envelope, ImageRequest, ObjectFence, Operation, PROTOCOL_VERSION, Reply};
use bento_store::{HostSeen, Store};
use bento_types::{Checksum, Host, Image, ImageVersion, Lease};
use bento_types::{HostHealth, HostId, InstanceId};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinSet;

/// How often the controller checks each configured runner (MULTI-NODE 20).
pub(crate) const INTERVAL: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How long an acknowledged network apply counts as current. Kernel state
/// can change with no restart: a flushed ruleset, a deleted route, a
/// destroyed bridge. Applying is idempotent, so after this bound the
/// controller sends again even when the digest is the same, as it does
/// for its own machine on every tick (MULTI-NODE 8.2).
const NETWORK_RESEND_AFTER: Duration = Duration::from_secs(5 * 60);
pub(crate) const IMAGE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// The network seam for one runner call. Tests use an in-memory fake.
#[async_trait]
trait Client: Send + Sync {
    async fn call(&self, endpoint: &str, envelope: Envelope) -> Result<Reply, String>;
}

struct HttpClient;

#[async_trait]
impl Client for HttpClient {
    async fn call(&self, endpoint: &str, envelope: Envelope) -> Result<Reply, String> {
        bento_runner::client::RunnerClient::new(endpoint)
            .call(envelope)
            .await
            .map_err(|error| error.to_string())
    }
}

/// One image version reported by one runner.
#[derive(Debug)]
pub(crate) struct HostImage {
    pub(crate) checksum: Checksum,
}

/// Sends fenced image work and records the version that each runner reports.
#[derive(Clone)]
pub(crate) struct ImageSync {
    store: Store,
    client: Arc<dyn Client>,
    lease: watch::Receiver<Lease>,
    request_timeout: Duration,
}

impl ImageSync {
    pub(crate) fn new(store: Store, lease: watch::Receiver<Lease>) -> Self {
        Self {
            store,
            client: Arc::new(HttpClient),
            lease,
            request_timeout: IMAGE_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_client(store: Store, lease: watch::Receiver<Lease>, client: Arc<dyn Client>) -> Self {
        Self {
            store,
            client,
            lease,
            request_timeout: IMAGE_TIMEOUT,
        }
    }

    /// Syncs the allowlist to one runner, keeping the version it already
    /// uses for each image.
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
                    %error,
                    "runner image sync failed"
                );
            }
        }
        Ok(())
    }

    /// Makes one runner fetch or retain an image and records its answer.
    /// The source is the one for the runner's own architecture; an image
    /// with none is skipped and answers `None` (MULTI-NODE 13.2).
    pub(crate) async fn ensure(
        &self,
        host: &Host,
        image: &Image,
        have: Option<Checksum>,
    ) -> Result<Option<HostImage>> {
        if host.machine_id.is_none() {
            anyhow::bail!("runner {} has not reported its machine identity", host.name);
        }
        let arch = self
            .store
            .host_observation(host.id)
            .await?
            .and_then(|seen| seen.arch)
            .ok_or_else(|| {
                anyhow::anyhow!("runner {} has not reported its architecture", host.name)
            })?;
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
        let current = self.lease.borrow().clone();
        let object = self.object_fence(&request, current.epoch).await?;
        let reply = send(
            self.client.as_ref(),
            host.endpoint
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("runner {} has no endpoint", host.name))?,
            host,
            &current,
            Operation::EnsureImage { image: request },
            Some(object),
            self.request_timeout,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let Reply::ImageReady {
            name,
            arch: reported_arch,
            checksum,
            already_present: _,
            size,
            virtual_size,
        } = reply
        else {
            anyhow::bail!("runner answered {reply:?} to an image request");
        };
        if name != image.name || reported_arch != arch {
            anyhow::bail!(
                "runner answered with {name:?} for {reported_arch}, expected {:?} for {arch}",
                image.name
            );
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
            tracing::info!(
                runner_id = host.id.0,
                runner = %host.name,
                image = %name,
                %checksum,
                "runner gained image version"
            );
        }
        Ok(Some(HostImage { checksum }))
    }

    async fn object_fence(&self, request: &ImageRequest, epoch: i64) -> Result<ObjectFence> {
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
        let digest = Checksum::from_digest(&hasher.finalize().into()).to_string();
        let generation = self
            .store
            .next_dispatch_generation(request.name.clone(), epoch)
            .await?;
        Ok(ObjectFence {
            object_id: request.name.clone(),
            generation,
            digest,
        })
    }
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

/// Restores the instances of one runner after a restart (MULTI-NODE 14.3).
/// Tests use a recording fake.
#[async_trait]
pub(crate) trait HostRestore: Send + Sync {
    async fn restore_host(&self, host_id: HostId) -> Result<()>;
}

/// Sends each machine the network it should have (MULTI-NODE 8).
///
/// The state is a full description, not a set of increments, and applying
/// it twice changes nothing the second time. A machine therefore converges
/// by being told the whole answer again, which is what lets one that was
/// unreachable catch up without replaying what it missed.
#[derive(Clone)]
pub(crate) struct NetworkSync {
    store: Store,
    client: Arc<dyn Client>,
    lease: watch::Receiver<Lease>,
    plan: bento_network::Plan,
    high_ports: bento_network::PortRange,
    /// The machine running the frontends. Every other machine permits it
    /// to reach a guest's published ports (MULTI-NODE 8.4).
    controller_host_id: HostId,
    /// The last state each machine acknowledged, by digest, and when. It
    /// saves a call and a log line when nothing changed; it is not
    /// correctness, because applying the same state again is harmless.
    /// An entry older than [`NETWORK_RESEND_AFTER`] is not trusted.
    applied: Arc<Mutex<HashMap<HostId, (String, std::time::Instant)>>>,
    clock: Arc<dyn Fn() -> std::time::Instant + Send + Sync>,
    /// The last kernel boot ID each machine reported (MULTI-NODE 8.2).
    boots: Arc<Mutex<HashMap<HostId, String>>>,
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
            applied: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(std::time::Instant::now),
            boots: Arc::new(Mutex::new(HashMap::new())),
            request_timeout: REQUEST_TIMEOUT,
        }
    }

    /// Records the boot ID a machine just reported, and forgets what was
    /// sent it when the ID changed.
    ///
    /// A reboot erases the routes, proxy ARP, and masquerade that the last
    /// `ApplyNetwork` installed, while the database still describes the
    /// same state. The digest cache would then skip every later send. A
    /// new boot ID is the evidence of the restart, so it drops the cached
    /// digest and the next sync resends (MULTI-NODE 8.2). An empty ID
    /// means the runner does not report one, so nothing is inferred.
    ///
    /// Returns true when the ID differs from the last known one. The
    /// caller then restores the runner's instances (MULTI-NODE 14.3).
    pub(crate) async fn note_boot(&self, host_id: HostId, boot_id: &str) -> bool {
        if boot_id.is_empty() {
            return false;
        }
        let previous = self.boots.lock().await.insert(host_id, boot_id.to_owned());
        let changed = previous.is_some_and(|previous| previous != boot_id);
        if changed {
            self.applied.lock().await.remove(&host_id);
            tracing::info!(
                runner_id = host_id.0,
                "runner rebooted, so its network is resent"
            );
        }
        changed
    }

    #[cfg(test)]
    fn with_client(mut self, client: Arc<dyn Client>) -> Self {
        self.client = client;
        self
    }

    #[cfg(test)]
    fn with_clock(
        mut self,
        clock: impl Fn() -> std::time::Instant + Send + Sync + 'static,
    ) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// Brings one machine's network to what the database says it is, and
    /// records whether that worked (MULTI-NODE 15).
    ///
    /// Returns true when the machine's network is converged: the apply
    /// worked, or it was skipped because the last apply of the same state
    /// worked. A skipped send writes no result, so it never clears an
    /// error. A failed apply writes the error, and it also drops the
    /// cached digest, so the next tick sends again.
    pub(crate) async fn converge(&self, host: &Host) -> bool {
        match self.sync_host(host).await {
            Ok(Applied::Unchanged) => true,
            Ok(Applied::Sent) => {
                self.record(host, Ok(())).await;
                true
            }
            Err(error) => {
                tracing::warn!(
                    runner_id = host.id.0,
                    runner = %host.name,
                    %error,
                    "runner network sync failed"
                );
                self.record(host, Err(format!("{error:#}"))).await;
                false
            }
        }
    }

    /// A failure to write the result is logged and nothing more: the poll
    /// must go on.
    async fn record(&self, host: &Host, result: std::result::Result<(), String>) {
        if let Err(error) = self.store.record_network_result(host.id, result).await {
            tracing::warn!(
                runner_id = host.id.0,
                runner = %host.name,
                %error,
                "could not record the network result"
            );
        }
    }

    async fn sync_host(&self, host: &Host) -> Result<Applied> {
        let result = self.apply(host).await;
        if result.is_err() {
            // The digest of a failed send must not count as sent.
            self.applied.lock().await.remove(&host.id);
        }
        result
    }

    async fn apply(&self, host: &Host) -> Result<Applied> {
        if host.machine_id.is_none() {
            anyhow::bail!("runner {} has not reported its machine identity", host.name);
        }
        let network = crate::netstate::machine_network(
            &self.store,
            self.plan,
            self.high_ports,
            host.id,
            self.controller_host_id,
        )
        .await?;
        // Refused here rather than on the machine, so a plan that would
        // black-hole traffic never leaves the controller (MULTI-NODE 8.3).
        network.check()?;

        let body = serde_json::to_string(&network)?;
        let digest = digest_of(&body);
        let now = (self.clock)();
        if self
            .applied
            .lock()
            .await
            .get(&host.id)
            .is_some_and(|(applied, at)| {
                *applied == digest && now.saturating_duration_since(*at) < NETWORK_RESEND_AFTER
            })
        {
            return Ok(Applied::Unchanged);
        }

        let current = self.lease.borrow().clone();
        let object = self.object_fence(host.id, &digest, current.epoch).await?;
        let reply = send(
            self.client.as_ref(),
            host.endpoint
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("runner {} has no endpoint", host.name))?,
            host,
            &current,
            Operation::ApplyNetwork { network },
            Some(object),
            self.request_timeout,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let Reply::NetworkApplied {
            bridges,
            routes_added,
            routes_removed,
            routes_unchanged,
        } = reply
        else {
            anyhow::bail!("runner answered {reply:?} to a network request");
        };
        self.applied
            .lock()
            .await
            .insert(host.id, (digest, (self.clock)()));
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

    async fn object_fence(&self, host_id: HostId, digest: &str, epoch: i64) -> Result<ObjectFence> {
        let object_id = format!("network:{host_id}");
        let generation = self
            .store
            .next_dispatch_generation(object_id.clone(), epoch)
            .await?;
        Ok(ObjectFence {
            object_id,
            generation,
            digest: digest.to_owned(),
        })
    }
}

#[cfg(test)]
#[path = "runners_network_tests.rs"]
mod network_sync_tests;

fn digest_of(body: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(body.as_bytes());
    let mut digest = String::from("sha256-");
    for byte in hasher.finalize() {
        write!(&mut digest, "{byte:02x}").expect("writing to a string cannot fail");
    }
    digest
}

/// Sends instance work to the machine that will run it
/// (MULTI-NODE 13.1).
///
/// Provisioning is fenced like every other change: it names the object it
/// changes and the generation it belongs to, so a request that arrives
/// late cannot build an instance the controller has since given up on
/// (MULTI-NODE 11.3).
/// Where a process gets the lease it speaks under (MULTI-NODE 11.3).
///
/// One deployment has one controller, and it is the only process that
/// holds the lease. The SSH frontend is not that process, but it still
/// creates instances, so it names the lease the controller holds rather
/// than taking a second one. The runner orders their work by epoch and
/// object generation either way.
#[derive(Clone)]
enum LeaseSource {
    Held(watch::Receiver<Lease>),
    Current(Store),
}

impl LeaseSource {
    async fn lease(&self) -> Result<Lease> {
        match self {
            LeaseSource::Held(receiver) => Ok(receiver.borrow().clone()),
            LeaseSource::Current(store) => store.lease().await?.ok_or_else(|| {
                anyhow::anyhow!(
                    "no controller holds the lease, so nothing may change another machine"
                )
            }),
        }
    }
}

#[derive(Clone)]
pub(crate) struct InstanceSync {
    client: Arc<dyn Client>,
    lease: LeaseSource,
    /// Where the per-object generation comes from. It is the database,
    /// not a counter in this process, because more than one process
    /// dispatches (MULTI-NODE 11.3).
    store: Store,
    request_timeout: Duration,
}

impl InstanceSync {
    /// For the controller, which holds and renews the lease.
    pub(crate) fn new(store: Store, lease: watch::Receiver<Lease>) -> Self {
        Self::with_source(store, LeaseSource::Held(lease))
    }

    /// For a process of the same deployment that is not the controller,
    /// such as the SSH frontend. It reads the lease rather than holding
    /// one.
    pub(crate) fn following(store: Store) -> Self {
        Self::with_source(store.clone(), LeaseSource::Current(store))
    }

    fn with_source(store: Store, lease: LeaseSource) -> Self {
        Self {
            client: Arc::new(HttpClient),
            lease,
            store,
            // Building an instance copies no image, but it does create a
            // qcow2 overlay and resize it, which is slower than a poll.
            request_timeout: Duration::from_secs(5 * 60),
        }
    }

    /// Builds one instance on one machine and returns what it observed.
    pub(crate) async fn provision(
        &self,
        host: &Host,
        spec: &bento_lifecycle::ProvisionSpec,
    ) -> Result<bento_types::State> {
        let endpoint = host
            .endpoint
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("machine {} has no endpoint", host.name))?;
        if host.machine_id.is_none() {
            anyhow::bail!("machine {} has not reported its identity", host.name);
        }
        let request = bento_runner::ProvisionRequest {
            instance: bento_runner::InstanceRef {
                uuid: spec.instance.uuid,
                name: spec.instance.name.clone(),
            },
            base_checksum: spec.instance.base_checksum.clone(),
            arch: spec.instance.arch,
            disk_gib: spec.instance.disk_gib,
            vcpu: spec.instance.vcpu,
            memory_mib: spec.instance.memory_mib,
            nested: spec.instance.nested,
            ksm: spec.instance.ksm,
            network: spec.network.clone(),
            mac: spec.instance.mac,
            seed: spec.seed.clone(),
            start: spec.start,
        };
        let current = self.lease.lease().await?;
        let body = serde_json::to_string(&request)?;
        let object = self
            .object_fence(spec.instance.uuid, &digest_of(&body), current.epoch)
            .await?;
        let reply = send(
            self.client.as_ref(),
            endpoint,
            host,
            &current,
            Operation::ProvisionInstance {
                provision: Box::new(request),
            },
            Some(object),
            self.request_timeout,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        match reply {
            Reply::Provisioned { state } => Ok(state),
            other => anyhow::bail!("machine answered {other:?} to a provision request"),
        }
    }

    /// Defines an existing instance again on its own machine and keeps
    /// its files (MULTI-NODE 11.5). A rename and a resize go here, never
    /// to `RemoveInstance`, which deletes the disk.
    pub(crate) async fn redefine(
        &self,
        host: &Host,
        request: bento_runner::RedefineRequest,
    ) -> Result<bento_types::State> {
        let endpoint = host
            .endpoint
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("machine {} has no endpoint", host.name))?;
        let current = self.lease.lease().await?;
        let body = serde_json::to_string(&request)?;
        let object = self
            .object_fence(request.instance.uuid, &digest_of(&body), current.epoch)
            .await?;
        let reply = send(
            self.client.as_ref(),
            endpoint,
            host,
            &current,
            Operation::RedefineInstance {
                redefine: Box::new(request),
            },
            Some(object),
            self.request_timeout,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        match reply {
            Reply::Changed { state } => Ok(state),
            other => anyhow::bail!("machine answered {other:?} to a redefine request"),
        }
    }

    /// Grows the overlay of an instance on its own machine (SPEC 11.1,
    /// MULTI-NODE 11.5).
    pub(crate) async fn resize_disk(
        &self,
        host: &Host,
        instance: bento_runner::InstanceRef,
        disk_gib: u64,
    ) -> Result<bento_types::State> {
        self.change(host, Operation::ResizeDisk { instance, disk_gib })
            .await
    }

    /// Sends a read, which needs no object and records no generation.
    pub(crate) async fn read(&self, host: &Host, op: Operation) -> Result<Reply> {
        let endpoint = host
            .endpoint
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("machine {} has no endpoint", host.name))?;
        let current = self.lease.lease().await?;
        send(
            self.client.as_ref(),
            endpoint,
            host,
            &current,
            op,
            None,
            Duration::from_secs(10),
        )
        .await
        .map_err(anyhow::Error::msg)
    }

    /// Sends a change and returns the state the machine observed after it.
    pub(crate) async fn change(&self, host: &Host, op: Operation) -> Result<bento_types::State> {
        let endpoint = host
            .endpoint
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("machine {} has no endpoint", host.name))?;
        let uuid = match &op {
            Operation::StartInstance { instance }
            | Operation::StopInstance { instance }
            | Operation::RebootInstance { instance }
            | Operation::RemoveInstance { instance }
            | Operation::ResizeDisk { instance, .. } => instance.uuid,
            other => anyhow::bail!("{other:?} is not an instance change"),
        };
        let current = self.lease.lease().await?;
        let digest = digest_of(&serde_json::to_string(&op)?);
        let object = self.object_fence(uuid, &digest, current.epoch).await?;
        let reply = send(
            self.client.as_ref(),
            endpoint,
            host,
            &current,
            op,
            Some(object),
            self.request_timeout,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        match reply {
            Reply::Changed { state } => Ok(state),
            other => anyhow::bail!("machine answered {other:?} to an instance change"),
        }
    }

    async fn object_fence(
        &self,
        uuid: InstanceId,
        digest: &str,
        epoch: i64,
    ) -> Result<ObjectFence> {
        // The UUID is the identifier of an instance; the name is a label
        // (SPEC 7.2).
        let generation = self
            .store
            .next_dispatch_generation(uuid.to_string(), epoch)
            .await?;
        Ok(ObjectFence {
            object_id: uuid.to_string(),
            generation,
            digest: digest.to_owned(),
        })
    }
}

/// Reads what another machine and its guests are using, for the
/// dashboard charts (SPEC 14.4, MULTI-NODE 20).
///
/// It is a read, so it takes no object generation and records nothing on
/// the runner. It exists so the sampler in `metrics` needs to know
/// nothing about the runner protocol.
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
    async fn sample(&self, host: &Host) -> Result<bento_runner::Samples, String> {
        match self.sync.read(host, Operation::Sample).await {
            Ok(Reply::Samples(samples)) => Ok(samples),
            Ok(other) => Err(format!("machine answered {other:?} to a sample request")),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// One machine's hypervisor, reached through its runner
/// (MULTI-NODE 13.1).
///
/// Starting, stopping, rebooting, and removing an instance all act on
/// the domain, and the domain is on the machine that runs it. This makes
/// that machine look like a local libvirt connection, so the lifecycle
/// code above it does not branch on where an instance lives.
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
        removing: bool,
    ) -> std::result::Result<bento_types::State, bento_hypervisor::Error> {
        // A missing domain is `DomainNotFound`, as from a local libvirt.
        // The lifecycle relies on that to remove a row whose domain is
        // already gone (SPEC 11.1).
        let listed = bento_hypervisor::Hypervisor::list(self)
            .await?
            .into_iter()
            .find(|domain| domain.name == name)
            .map(|domain| domain.uuid);
        let uuid = match listed {
            Some(uuid) => uuid,
            // A remove whose domain is gone may still have files to
            // delete: an earlier attempt can stop between the undefine
            // and the unlink. The row names the instance, so the request
            // still goes out and the machine removes what is left
            // (MULTI-NODE 14.2). With no row there is nothing to name.
            None if removing => self
                .sync
                .store
                .instance_by_name(name)
                .await
                .ok()
                .filter(|row| row.host_id == self.host.id)
                .map(|row| row.uuid)
                .ok_or_else(|| bento_hypervisor::Error::DomainNotFound(name.to_owned()))?,
            None => return Err(bento_hypervisor::Error::DomainNotFound(name.to_owned())),
        };
        let instance = bento_runner::InstanceRef {
            uuid,
            name: name.to_owned(),
        };
        self.sync
            .change(&self.host, op(instance))
            .await
            .map_err(|error| bento_hypervisor::Error::Remote(error.to_string()))
    }
}

#[async_trait]
impl bento_hypervisor::Hypervisor for RunnerHypervisor {
    async fn create(&self, _xml: &str) -> std::result::Result<(), bento_hypervisor::Error> {
        // Building an instance on another machine sends facts, not XML:
        // the machine renders its own paths (MULTI-NODE 11.2). That is
        // `Fleet::provision`, and nothing reaches this.
        Err(bento_hypervisor::Error::Remote(
            "a domain on another machine is defined by provisioning it, not by XML".into(),
        ))
    }

    async fn start(&self, name: &str) -> std::result::Result<(), bento_hypervisor::Error> {
        self.act(
            |instance| Operation::StartInstance { instance },
            name,
            false,
        )
        .await
        .map(|_| ())
    }

    async fn stop(
        &self,
        name: &str,
    ) -> std::result::Result<bento_hypervisor::StopResult, bento_hypervisor::Error> {
        // The machine reports the state it observed, not the manner of
        // the stop. The controller stores observed state (SPEC 11.2), so
        // a graceful answer is the honest one to give here.
        self.act(|instance| Operation::StopInstance { instance }, name, false)
            .await
            .map(|_| bento_hypervisor::StopResult::Graceful)
    }

    async fn reboot(&self, name: &str) -> std::result::Result<(), bento_hypervisor::Error> {
        self.act(
            |instance| Operation::RebootInstance { instance },
            name,
            false,
        )
        .await
        .map(|_| ())
    }

    async fn remove(&self, name: &str) -> std::result::Result<(), bento_hypervisor::Error> {
        self.act(
            |instance| Operation::RemoveInstance { instance },
            name,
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
            .map_err(|error| bento_hypervisor::Error::Remote(error.to_string()))?;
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
            other => Err(bento_hypervisor::Error::Remote(format!(
                "machine answered {other:?} to an inventory request"
            ))),
        }
    }

    async fn state(
        &self,
        name: &str,
    ) -> std::result::Result<bento_types::State, bento_hypervisor::Error> {
        self.list()
            .await?
            .into_iter()
            .find(|domain| domain.name == name)
            .map(|domain| domain.state)
            .ok_or_else(|| bento_hypervisor::Error::DomainNotFound(name.to_owned()))
    }
}

/// Polls all runner endpoints and records their last known state.
pub(crate) struct PollTask {
    store: Store,
    client: Arc<dyn Client>,
    lease: watch::Receiver<Lease>,
    request_timeout: Duration,
    /// Present when the controller also converges runner networks. Tests
    /// that only exercise health polling leave it out.
    network: Option<NetworkSync>,
    /// This machine. Its instances are observed by the lifecycle poller
    /// against local libvirt, so the runner poll leaves them alone.
    local_host_id: Option<HostId>,
    /// Starts the instances of a runner that restarted (MULTI-NODE 14.3).
    restore: Option<Arc<dyn HostRestore>>,
    /// Hosts with a restore task now. `observe_instances` keeps a
    /// `starting` row for a shut-off domain of these hosts.
    restoring: Arc<std::sync::Mutex<HashSet<HostId>>>,
}

/// What `PollTask::run` keeps between sweeps.
#[derive(Default)]
struct Sweep {
    image_tasks: JoinSet<(HostId, Result<()>)>,
    syncing: HashSet<HostId>,
    /// Which host each image task works for, so a task that panics
    /// still frees its host (MULTI-NODE 20).
    running: HashMap<tokio::task::Id, HostId>,
    restore_tasks: JoinSet<(HostId, Result<()>)>,
    restore_running: HashMap<tokio::task::Id, HostId>,
    /// Hosts that still need a restore: a new boot ID or a first healthy
    /// sight, and no restore has finished since.
    pending_restore: HashSet<HostId>,
    /// Hosts seen healthy since the controller started.
    known: HashSet<HostId>,
}

impl PollTask {
    pub(crate) fn new(
        store: Store,
        lease: watch::Receiver<Lease>,
        network: NetworkSync,
        local_host_id: HostId,
        restore: Arc<dyn HostRestore>,
    ) -> Self {
        Self {
            store,
            client: Arc::new(HttpClient),
            lease,
            request_timeout: REQUEST_TIMEOUT,
            network: Some(network),
            local_host_id: Some(local_host_id),
            restore: Some(restore),
            restoring: Arc::default(),
        }
    }

    #[cfg(test)]
    fn with_client(store: Store, lease: watch::Receiver<Lease>, client: Arc<dyn Client>) -> Self {
        Self {
            store,
            client,
            lease,
            request_timeout: REQUEST_TIMEOUT,
            network: None,
            local_host_id: None,
            restore: None,
            restoring: Arc::default(),
        }
    }

    /// Runs one sweep at startup and every 30 seconds after that.
    pub(crate) async fn run<F>(self, shutdown: F)
    where
        F: Future<Output = ()>,
    {
        tokio::pin!(shutdown);
        let mut ticker = tokio::time::interval(INTERVAL);
        let image_sync = ImageSync {
            store: self.store.clone(),
            client: Arc::clone(&self.client),
            lease: self.lease.clone(),
            request_timeout: IMAGE_TIMEOUT,
        };
        let mut sweep = Sweep::default();
        // A late sweep must not cause a burst of calls to every runner.
        // Such a burst adds load but gives no new state (MULTI-NODE 20).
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
                    finish_image_task(result, &mut sweep.running, &mut sweep.syncing);
                }
                Some(result) = sweep.restore_tasks.join_next_with_id(), if !sweep.restore_tasks.is_empty() => {
                    self.finish_restore(result, &mut sweep);
                }
                _ = ticker.tick() => {
                    match self.tick().await {
                        Ok(hosts) => self.sweep(hosts, &image_sync, &mut sweep).await,
                        Err(error) => tracing::warn!(%error, "runner poll failed"),
                    }
                }
            }
        }
    }

    /// Acts on the runners that answered healthy in this tick.
    async fn sweep(&self, hosts: Vec<(Host, String)>, image_sync: &ImageSync, sweep: &mut Sweep) {
        for (host, boot_id) in hosts {
            // A restore is wanted after a reboot and after a controller
            // start. The local machine has its own restore at start-up.
            let remote = self.local_host_id != Some(host.id);
            if remote && sweep.known.insert(host.id) {
                sweep.pending_restore.insert(host.id);
            }
            // The network is converged before the image sync is started,
            // because a slow image fetch must not hold back a route an
            // existing guest needs (MULTI-NODE 8.2).
            let mut converged = true;
            if let Some(network) = &self.network {
                // A new boot ID drops the cached send so a rebooted
                // runner gets its routes back (MULTI-NODE 8.2).
                if network.note_boot(host.id, &boot_id).await && remote {
                    sweep.pending_restore.insert(host.id);
                }
                converged = network.converge(&host).await;
            }
            // The runner is healthy (it is in this list) and its network
            // is converged, so instances may start (MULTI-NODE 14.3). A
            // failed apply keeps the restore pending for a later tick.
            if converged
                && sweep.pending_restore.contains(&host.id)
                && !sweep.restore_running.values().any(|id| *id == host.id)
                && let Some(restore) = &self.restore
            {
                sweep.pending_restore.remove(&host.id);
                self.restoring
                    .lock()
                    .expect("restoring set")
                    .insert(host.id);
                let restore = Arc::clone(restore);
                let host_id = host.id;
                let task = sweep
                    .restore_tasks
                    .spawn(async move { (host_id, restore.restore_host(host_id).await) });
                sweep.restore_running.insert(task.id(), host_id);
            }
            if sweep.syncing.insert(host.id) {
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
    /// A failed restore stays pending, so a later tick tries again.
    fn finish_restore(
        &self,
        result: std::result::Result<
            (tokio::task::Id, (HostId, Result<()>)),
            tokio::task::JoinError,
        >,
        sweep: &mut Sweep,
    ) {
        let (host_id, failed) = match result {
            Ok((id, (host_id, outcome))) => {
                sweep.restore_running.remove(&id);
                match outcome {
                    Ok(()) => (host_id, false),
                    Err(error) => {
                        tracing::warn!(runner_id = host_id.0, %error, "runner restore failed");
                        (host_id, true)
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "runner restore task failed");
                match sweep.restore_running.remove(&error.id()) {
                    Some(host_id) => (host_id, true),
                    None => return,
                }
            }
        };
        self.restoring
            .lock()
            .expect("restoring set")
            .remove(&host_id);
        if failed {
            sweep.pending_restore.insert(host_id);
        }
    }

    async fn tick(&self) -> Result<Vec<(Host, String)>> {
        let mut polls = JoinSet::new();
        for host in self.store.hosts().await? {
            let Some(endpoint) = host.endpoint.clone() else {
                continue;
            };
            let store = self.store.clone();
            let client = Arc::clone(&self.client);
            let lease = self.lease.clone();
            let request_timeout = self.request_timeout;
            let local = self.local_host_id == Some(host.id);
            let restoring = Arc::clone(&self.restoring);
            polls.spawn(async move {
                let before = store
                    .host_observation(host.id)
                    .await?
                    .map_or(HostHealth::Unknown, |seen| seen.health);
                let PolledHost { seen, boot_id } =
                    poll_host(client.as_ref(), &endpoint, &host, &lease, request_timeout).await;
                let healthy = seen.error.is_none();
                let after = store.observe_host(host.id, seen).await?;
                if before != after {
                    // A stable poll stays quiet. Operators need only state
                    // changes in the normal log stream (MULTI-NODE 20).
                    tracing::info!(
                        runner_id = host.id.0,
                        runner = %host.name,
                        old_health = before.as_str(),
                        health = after.as_str(),
                        "runner health changed"
                    );
                }
                // A guest on another machine is not in this machine's
                // libvirt, so the local poller never sees it. Without
                // this its row would keep whatever state it was created
                // with, and a guest that had stopped would read as
                // running for ever (MULTI-NODE 20).
                if healthy && !local {
                    let restoring = restoring.lock().expect("restoring set").contains(&host.id);
                    match observe_instances(
                        client.as_ref(),
                        &endpoint,
                        &host,
                        &lease,
                        request_timeout,
                        &store,
                        restoring,
                    )
                    .await
                    {
                        Ok(0) => {}
                        Ok(count) => tracing::debug!(
                            runner = %host.name,
                            instances = count,
                            "observed instance states on another machine"
                        ),
                        Err(error) => tracing::warn!(
                            runner_id = host.id.0,
                            runner = %host.name,
                            %error,
                            "could not observe instance states"
                        ),
                    }
                }
                if healthy {
                    Ok::<_, bento_store::Error>(Some((store.host(host.id).await?, boot_id)))
                } else {
                    Ok(None)
                }
            });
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
}

/// Records the observed state of the instances one machine runs.
///
/// It updates only the rows that machine holds. A row for another
/// machine is left alone, because this answer says nothing about it.
async fn observe_instances(
    client: &dyn Client,
    endpoint: &str,
    host: &Host,
    lease: &watch::Receiver<Lease>,
    request_timeout: Duration,
    store: &Store,
    restoring: bool,
) -> Result<usize> {
    // A machine that holds no instance has nothing to say about one, so
    // it is not asked. A new machine is polled for health long before it
    // is given anything to run.
    let rows = store.instances_on_host(host.id).await?;
    if rows.is_empty() {
        return Ok(0);
    }

    let current = lease.borrow().clone();
    let reply = send(
        client,
        endpoint,
        host,
        &current,
        Operation::Inventory,
        None,
        request_timeout,
    )
    .await
    .map_err(anyhow::Error::msg)?;
    let Reply::Inventory(inventory) = reply else {
        anyhow::bail!("runner answered {reply:?} to an inventory request");
    };
    let seen: HashMap<InstanceId, bento_types::State> = inventory
        .domains
        .into_iter()
        .map(|domain| (domain.uuid, domain.state))
        .collect();

    // A row this machine holds with no domain has stopped, or was never
    // built. Either way it is not running, and saying so is what lets the
    // dashboard show the truth.
    let mut states = HashMap::new();
    for instance in rows {
        let observed = seen.get(&instance.uuid).copied();
        let state = observed.unwrap_or(bento_types::State::Stopped);
        // `restore_host` writes `starting` before each start. A shut-off
        // domain is the state before the start, so while a restore runs
        // for this machine the row keeps `starting`, as the local poll
        // does (MULTI-NODE 14.3). A row with no domain is still fixed.
        if restoring
            && instance.state == bento_types::State::Starting
            && observed == Some(bento_types::State::Stopped)
        {
            continue;
        }
        if state != instance.state {
            states.insert(instance.uuid, state);
        }
    }
    let changed = states.len();
    store.update_observed_states(states).await?;
    Ok(changed)
}

/// What one health and capability poll of a machine found.
struct PolledHost {
    seen: HostSeen,
    /// Empty when the runner did not answer or reports none.
    boot_id: String,
}

impl PolledHost {
    fn failed(error: impl std::fmt::Display) -> Self {
        Self {
            seen: failed(error.to_string()),
            boot_id: String::new(),
        }
    }
}

async fn poll_host(
    client: &dyn Client,
    endpoint: &str,
    host: &Host,
    lease: &watch::Receiver<Lease>,
    request_timeout: Duration,
) -> PolledHost {
    let current = lease.borrow().clone();
    let health = match send(
        client,
        endpoint,
        host,
        &current,
        Operation::Health,
        None,
        request_timeout,
    )
    .await
    {
        Ok(Reply::Health(health)) => health,
        Ok(reply) => {
            return PolledHost::failed(format!("runner answered {reply:?} to a health request"));
        }
        Err(error) => return PolledHost::failed(error),
    };

    let current = lease.borrow().clone();
    let capabilities = match send(
        client,
        endpoint,
        host,
        &current,
        Operation::Capabilities,
        None,
        request_timeout,
    )
    .await
    {
        Ok(Reply::Capabilities(capabilities)) => capabilities,
        Ok(reply) => {
            return PolledHost::failed(format!(
                "runner answered {reply:?} to a capabilities request"
            ));
        }
        Err(error) => return PolledHost::failed(error),
    };

    let seen = HostSeen {
        machine_id: Some(health.machine_id),
        accepted_epoch: health.accepted_epoch,
        arch: Some(capabilities.arch),
        cpu_count: Some(capabilities.cpu_count),
        memory_total_mib: Some(capabilities.memory_total_mib),
        storage_total_gib: Some(capabilities.storage_total_gib),
        storage_available_gib: Some(capabilities.storage_available_gib),
        hypervisor_version: Some(capabilities.hypervisor_version),
        error: None,
    };
    PolledHost {
        seen,
        boot_id: health.boot_id,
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
) -> Result<Reply, String> {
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
        Ok(result) => result,
        Err(_) => Err(format!(
            "runner request timed out after {} seconds",
            request_timeout.as_secs()
        )),
    }
}

fn failed(error: String) -> HostSeen {
    // Empty figures preserve the last good report in the store. The error
    // changes only reachability (MULTI-NODE 20).
    HostSeen {
        error: Some(error),
        ..HostSeen::default()
    }
}

/// Frees the host of a finished image task, also when the task panicked
/// or was cancelled. A host left in `syncing` would never get an image
/// sync again before a restart (MULTI-NODE 20).
fn finish_image_task(
    result: std::result::Result<(tokio::task::Id, (HostId, Result<()>)), tokio::task::JoinError>,
    running: &mut HashMap<tokio::task::Id, HostId>,
    syncing: &mut HashSet<HostId>,
) {
    match result {
        Ok((id, (host_id, outcome))) => {
            running.remove(&id);
            syncing.remove(&host_id);
            if let Err(error) = outcome {
                tracing::warn!(runner_id = host_id.0, %error, "runner image sync stopped");
            }
        }
        Err(error) => {
            if let Some(host_id) = running.remove(&error.id()) {
                syncing.remove(&host_id);
            }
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
        replies: Mutex<VecDeque<Result<Reply, String>>>,
        calls: Mutex<Vec<(String, Envelope)>>,
    }

    impl FakeClient {
        fn new(replies: Vec<Result<Reply, String>>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl Client for FakeClient {
        async fn call(&self, endpoint: &str, envelope: Envelope) -> Result<Reply, String> {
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

    fn health() -> Reply {
        Reply::Health(Health {
            protocol_version: PROTOCOL_VERSION,
            machine_id: MACHINE_ID.into(),
            hostname: "runner-a.example.org".into(),
            accepted_epoch: 6,
            boot_id: "boot-1".into(),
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
        // error, so such a row could not be removed (SPEC 11.1).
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

        let error = bento_hypervisor::Hypervisor::start(&hypervisor, "gone")
            .await
            .unwrap_err();

        assert!(
            matches!(error, bento_hypervisor::Error::DomainNotFound(ref name) if name == "gone"),
            "{error:?}"
        );
        // Only the inventory read went out; nothing was sent to start.
        assert_eq!(client.calls.lock().unwrap().len(), 1);

        // With no row either, a remove has nothing to name and also
        // sends nothing.
        client
            .replies
            .lock()
            .unwrap()
            .push_back(Ok(Reply::Inventory(bento_runner::Inventory {
                domains: vec![],
            })));
        let error = bento_hypervisor::Hypervisor::remove(&hypervisor, "gone")
            .await
            .unwrap_err();
        assert!(matches!(error, bento_hypervisor::Error::DomainNotFound(_)));
        assert_eq!(client.calls.lock().unwrap().len(), 2);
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
        // reach the runner (MULTI-NODE 14.2).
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

        bento_hypervisor::Hypervisor::remove(&hypervisor, "web")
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
        let client = FakeClient::new(vec![Ok(Reply::Inventory(bento_runner::Inventory {
            domains,
        }))]);
        observe_instances(
            &client,
            ENDPOINT,
            &host,
            &lease(),
            REQUEST_TIMEOUT,
            &store,
            restoring,
        )
        .await
        .unwrap();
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
        }
    }

    #[tokio::test]
    async fn a_restore_keeps_starting_for_a_shut_off_domain() {
        // `restore_host` writes `starting` before each start. The poll
        // must not turn it back into `stopped` (MULTI-NODE 14.3).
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
        // The machine renders its own paths from its own configuration
        // (MULTI-NODE 11.2). What travels is the identity, the image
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
                    machine_id: Some("167eeb6836c44115aa084e7780e4328c".into()),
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
    async fn two_processes_never_send_one_generation_for_one_instance() {
        // `serve` and the SSH frontend both change instances, under the
        // one lease the controller holds. A runner refuses two orders
        // that claim one generation but want different things, because it
        // cannot tell which is right (MULTI-NODE 11.3). Counting in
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
                    machine_id: Some("167eeb6836c44115aa084e7780e4328c".into()),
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
        // would let it act on the wrong one (MULTI-NODE 11.2).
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

        let changed = observe_instances(
            client.as_ref(),
            ENDPOINT,
            &host,
            &lease(),
            REQUEST_TIMEOUT,
            &store,
            false,
        )
        .await
        .unwrap();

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
            Err("runner transport: connection refused".into()),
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
            Some("runner transport: connection refused")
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
                    machine_id: Some(MACHINE_ID.into()),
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
        let sync = ImageSync::with_client(store.clone(), lease(), client.clone());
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
        let sync = ImageSync::with_client(store.clone(), lease(), client.clone());
        let image = store.image("debian-13").await.unwrap();

        assert!(sync.ensure(&host, &image, None).await.unwrap().is_none());
        assert!(client.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_panicked_image_task_frees_its_host() {
        let mut tasks: JoinSet<(HostId, Result<()>)> = JoinSet::new();
        let mut running = HashMap::new();
        let mut syncing = HashSet::new();
        syncing.insert(HostId(7));
        let task = tasks.spawn(async { panic!("image sync broke") });
        running.insert(task.id(), HostId(7));

        let result = tasks.join_next_with_id().await.unwrap();
        assert!(result.is_err());
        finish_image_task(result, &mut running, &mut syncing);

        assert!(syncing.is_empty(), "the host must be free again");
        assert!(running.is_empty());
    }
}
