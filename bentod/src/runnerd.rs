//! The runner service for this machine.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use bento_hypervisor::{Client, Definer, DomainSampler, Hypervisor};
use bento_network::InterfaceFlag;
use bento_runner::{
    Capabilities, CopyRequest, CpuTimeSample, Domain, DomainUsage, Fence, FenceConfig, Health,
    Host, HostError, HostSample, ImageRequest, InstanceRef, Inventory, PROTOCOL_VERSION,
    RedefineRequest, Reply, Samples, SqliteFence,
};
use bento_types::{Arch, Checksum, ImageSource, InstanceId, State};

use crate::setup::{App, host_checks, shutdown_signal};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;

/// The host operations behind the runner protocol.
struct LocalHost {
    hypervisor: Arc<Client>,
    fence: Arc<Fence>,
    machine_id: String,
    /// What libvirt says this machine runs.
    arch: Arch,
    hostname: String,
    storage_dir: PathBuf,
    /// Applies the whole nftables table in one transaction.
    firewall: Arc<dyn bento_network::Applier>,
    /// Applies guest routes and the proxy ARP flag.
    routes: Arc<dyn bento_network::RouteApplier>,
    firewalld: bento_network::Firewalld,
    /// Fetches image versions and makes overlays. It has no allowlist: a
    /// runner fetches what the controller names.
    images: Arc<bento_images::Store>,
    seeds: Arc<bento_cloudinit::Builder>,
    resizer: Arc<dyn bento_lifecycle::OverlayResizer>,
}

/// Adapts a source error to a [`HostError`] that names the step.
fn failed<E>(what: impl Into<String>) -> impl FnOnce(E) -> HostError
where
    E: std::error::Error + Send + Sync + 'static,
{
    let what = what.into();
    move |source| HostError::failed(what, source)
}

impl LocalHost {
    /// A runner builds only guests of its own architecture.
    fn check_arch(&self, requested: Arch) -> Result<(), HostError> {
        check_arch(self.arch, requested)
    }

    fn overlay_path(&self, uuid: InstanceId) -> PathBuf {
        overlay_path(&self.storage_dir, uuid)
    }

    /// The seed image exists only until the first boot settles.
    fn seed_iso_path(&self, uuid: InstanceId) -> PathBuf {
        self.storage_dir.join(format!("{uuid}-seed.iso"))
    }

    async fn seed_present(&self, uuid: InstanceId) -> bool {
        tokio::fs::try_exists(self.seed_iso_path(uuid))
            .await
            .unwrap_or(false)
    }

    /// Renders a domain with this machine's own paths; the controller sends
    /// facts, never paths.
    fn render(&self, facts: &DomainFacts<'_>) -> Result<String, HostError> {
        let uuid = facts.instance.uuid;
        bento_hypervisor::domain_xml(&bento_hypervisor::DomainSpec {
            name: facts.instance.name.clone(),
            uuid,
            vcpu: facts.vcpu,
            memory_mib: facts.memory_mib,
            disk_path: self.overlay_path(uuid).display().to_string(),
            iso_path: facts
                .with_seed_iso
                .then(|| self.seed_iso_path(uuid).display().to_string()),
            network: facts.network.to_owned(),
            mac: facts.mac,
            nested: facts.nested,
            ksm: facts.ksm,
            arch: facts.arch,
        })
        .map_err(failed(format!("render the domain of {uuid}")))
    }

    /// The state libvirt reports after the runner acted. A domain that
    /// vanished between the action and this read reads as stopped: the
    /// action itself worked.
    async fn observed(&self, instance: &InstanceRef) -> State {
        match self.hypervisor.state(&instance.name, instance.uuid).await {
            Ok(state) => state,
            Err(error) => {
                tracing::debug!(name = %instance.name, %error, "state after an action");
                State::Stopped
            }
        }
    }

    /// Builds the seed and defines the domain of an instance whose overlay is
    /// in place. A failure removes both files.
    async fn finish_build(
        &self,
        request: &bento_runner::ProvisionRequest,
    ) -> Result<Reply, HostError> {
        let uuid = request.instance.uuid;
        let overlay = self.overlay_path(uuid);
        let seed_iso = self.seed_iso_path(uuid);
        if let Err(error) = self.seeds.build(&request.seed, &seed_iso).await {
            self.unwind_provision(&overlay, None).await;
            return Err(HostError::failed(
                format!("build the seed of {uuid}"),
                error,
            ));
        }

        let facts = DomainFacts {
            instance: &request.instance,
            vcpu: request.vcpu,
            memory_mib: request.memory_mib,
            nested: request.nested,
            ksm: request.ksm,
            network: &request.network,
            mac: request.mac,
            arch: request.arch,
            with_seed_iso: true,
        };
        let xml = match self.render(&facts) {
            Ok(xml) => xml,
            Err(error) => {
                self.unwind_provision(&overlay, Some(&seed_iso)).await;
                return Err(error);
            }
        };

        // `create` defines and starts; `define` leaves the domain stopped,
        // as a restore of a desired-stopped instance needs.
        let defined = if request.start {
            Hypervisor::create(self.hypervisor.as_ref(), &xml).await
        } else {
            Definer::define(self.hypervisor.as_ref(), &xml).await
        };
        if let Err(error) = defined {
            self.unwind_provision(&overlay, Some(&seed_iso)).await;
            return Err(HostError::failed(format!("define {uuid}"), error));
        }

        let state = self.observed(&request.instance).await;
        tracing::info!(
            instance = %request.instance.name,
            uuid = %uuid,
            state = state.as_str(),
            "instance provisioned"
        );
        Ok(Reply::Provisioned { state })
    }

    /// Removes what a half-built instance left. A failure is logged, not
    /// returned: the caller reports why the build failed, and a second error
    /// would replace the cause with a consequence.
    async fn unwind_provision(&self, overlay: &Path, seed_iso: Option<&Path>) {
        for path in [Some(overlay), seed_iso].into_iter().flatten() {
            match tokio::fs::remove_file(path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "could not remove a file of a failed build");
                }
            }
        }
    }
}

fn overlay_path(storage_dir: &Path, uuid: InstanceId) -> PathBuf {
    storage_dir.join(format!("{uuid}.qcow2"))
}

fn check_arch(host: Arch, requested: Arch) -> Result<(), HostError> {
    if requested == host {
        Ok(())
    } else {
        Err(HostError::WrongArch { host, requested })
    }
}

/// What [`LocalHost::render`] needs, shared by provision and redefine.
struct DomainFacts<'a> {
    instance: &'a InstanceRef,
    vcpu: u32,
    memory_mib: u64,
    nested: bool,
    ksm: bool,
    network: &'a str,
    mac: bento_types::MacAddr,
    arch: Arch,
    with_seed_iso: bool,
}

impl<'a> DomainFacts<'a> {
    fn of(request: &'a RedefineRequest, instance: &'a InstanceRef, with_seed_iso: bool) -> Self {
        DomainFacts {
            instance,
            vcpu: request.vcpu,
            memory_mib: request.memory_mib,
            nested: request.nested,
            ksm: request.ksm,
            network: &request.network,
            mac: request.mac,
            arch: request.arch,
            with_seed_iso,
        }
    }
}

#[async_trait::async_trait]
impl Host for LocalHost {
    async fn health(&self) -> Result<Health, HostError> {
        Ok(Health {
            protocol_version: PROTOCOL_VERSION,
            machine_id: self.machine_id.clone(),
            hostname: self.hostname.clone(),
            accepted_epoch: self.fence.accepted_epoch()?,
            boot_id: bento_hostinfo::read_boot_id(),
        })
    }

    async fn capabilities(&self) -> Result<Capabilities, HostError> {
        let memory = bento_hostinfo::read_memory().map_err(failed("read host memory"))?;
        let storage = bento_hostinfo::disk_usage(&self.storage_dir).map_err(failed(format!(
            "read the storage volume at {}",
            self.storage_dir.display()
        )))?;
        Ok(Capabilities {
            arch: self.arch,
            cpu_count: u64::try_from(bento_hostinfo::cpu_count())
                .map_err(failed("read the processor count"))?,
            memory_total_mib: memory.total / MIB,
            storage_total_gib: storage.total / GIB,
            storage_available_gib: storage.available / GIB,
            // The libvirt client has no version call.
            hypervisor_version: "libvirt local RPC".to_owned(),
        })
    }

    async fn inventory(&self) -> Result<Inventory, HostError> {
        let listed = self
            .hypervisor
            .list()
            .await
            .map_err(failed("list domains"))?;
        let mut domains = Vec::with_capacity(listed.len());
        for domain in listed {
            domains.push(Domain {
                seed_present: self.seed_present(domain.uuid).await,
                uuid: domain.uuid,
                name: domain.name,
                state: domain.state,
            });
        }
        Ok(Inventory { domains })
    }

    async fn sample(&self) -> Result<Samples, HostError> {
        // A figure the machine cannot read leaves a gap in the chart; the
        // rest still reports.
        let memory = bento_hostinfo::read_memory().unwrap_or_default();
        let storage = bento_hostinfo::disk_usage(&self.storage_dir).unwrap_or_default();
        let host = HostSample {
            cpu: bento_hostinfo::read_cpu()
                .ok()
                .flatten()
                .map(|cpu| CpuTimeSample {
                    total: cpu.total,
                    idle: cpu.idle,
                }),
            memory_total_bytes: memory.total,
            memory_available_bytes: memory.available,
            storage_total_bytes: storage.total,
            storage_available_bytes: storage.available,
            cpu_count: u64::try_from(bento_hostinfo::cpu_count()).unwrap_or(0),
        };

        let mut domains = Vec::new();
        for domain in self
            .hypervisor
            .list()
            .await
            .map_err(failed("list domains"))?
        {
            // One failed domain must not cost the reading of the rest.
            let sample = match self.hypervisor.sample(&domain.name).await {
                Ok(Some(sample)) => sample,
                Ok(None) => continue,
                Err(error) => {
                    tracing::debug!(name = %domain.name, %error, "sample of a domain");
                    continue;
                }
            };
            domains.push(DomainUsage {
                uuid: domain.uuid,
                cpu_time_ns: sample.cpu_time_ns,
                vcpus: sample.vcpus,
                rss_kib: sample.rss_kib,
                storage_used_bytes: overlay_bytes(&self.overlay_path(domain.uuid)),
            });
        }
        Ok(Samples { host, domains })
    }

    async fn ensure_image(&self, image: &ImageRequest) -> Result<Reply, HostError> {
        self.check_arch(image.arch)?;
        let source = ImageSource {
            arch: image.arch,
            url: image.url.clone(),
            pinned: image.pinned.clone(),
        };
        let fetched = self
            .images
            .ensure(&source, image.have.as_ref())
            .await
            .map_err(failed(format!("fetch image {}", image.name)))?;
        Ok(Reply::ImageReady {
            name: image.name.clone(),
            arch: image.arch,
            checksum: fetched.checksum,
            already_present: fetched.already_present,
            size: fetched.size,
            virtual_size: fetched.virtual_size,
        })
    }

    async fn release_image(&self, checksum: &Checksum) -> Result<bool, HostError> {
        let deleted = self
            .images
            .release_file(checksum)
            .await
            .map_err(failed(format!("release image {checksum}")))?;
        if deleted {
            tracing::info!(%checksum, "deleted an unused image version");
        }
        Ok(deleted)
    }

    async fn apply_network(
        &self,
        network: &bento_network::MachineNetwork,
    ) -> Result<Reply, HostError> {
        // A wrong next hop or a doubly owned slot is a black hole that looks
        // like a healthy machine, so it never reaches the kernel.
        network.check().map_err(failed("check the network"))?;

        // Bridge, then route, then proxy ARP: an ARP answer
        // without a usable route is a convincing black hole.
        let networks = network.networks();
        for user in &networks {
            let xml = user
                .xml()
                .map_err(failed(format!("render network {}", user.name)))?;
            crate::adapters::NetworkEnsurer::ensure_network(
                self.hypervisor.as_ref(),
                &user.name,
                &xml,
            )
            .await
            .map_err(|error| HostError::failed(format!("ensure network {}", user.name), error))?;
        }

        let desired = network.routes().map_err(failed("derive the routes"))?;
        let converged = bento_network::converge(self.routes.as_ref(), &desired)
            .await
            .map_err(failed("converge the routes"))?;

        for bridge in network.proxy_arp_bridges() {
            // User bridges only, never host-wide.
            for flag in [InterfaceFlag::Forwarding, InterfaceFlag::ProxyArp] {
                self.routes
                    .enable_interface_flag(&bridge, flag)
                    .await
                    .map_err(failed(format!("enable {flag:?} on {bridge}")))?;
            }
        }

        bento_network::reload(self.firewall.as_ref(), &network.ruleset())
            .await
            .map_err(failed("reload the firewall"))?;

        // Only guest traffic across machines can be hidden by another
        // table's forward policy.
        if !network.remote_slots.is_empty() {
            let admitted =
                crate::runners::admit_guest_range(&self.firewalld, network.private_range).await;
            match bento_network::NftApplier::default()
                .foreign_forward_filters()
                .await
                .map(|mut tables| {
                    tables.retain(|table| !(admitted && table.starts_with("inet firewalld ")));
                    tables
                }) {
                Ok(tables) if !tables.is_empty() => tracing::warn!(
                    tables = tables.join(", "),
                    "another nftables table filters the forward hook; a guest of another machine \
                     that cannot be reached looks like a missing route (DEPLOYING.md, \"the host firewall\")"
                ),
                Ok(_) => {}
                Err(error) => tracing::debug!(%error, "could not read the other forward filters"),
            }
        }

        tracing::info!(
            bridges = networks.len(),
            added = converged.added.len(),
            removed = converged.removed.len(),
            unchanged = converged.unchanged,
            "network applied"
        );
        Ok(Reply::NetworkApplied {
            bridges: networks.len(),
            routes_added: converged.added.len(),
            routes_removed: converged.removed.len(),
            routes_unchanged: converged.unchanged,
        })
    }

    async fn provision(
        &self,
        request: &bento_runner::ProvisionRequest,
    ) -> Result<Reply, HostError> {
        self.check_arch(request.arch)?;
        let uuid = request.instance.uuid;
        let overlay = self.overlay_path(uuid);

        // Same order and unwinding as a local create: each step
        // undoes the ones before it.
        self.images
            .create_overlay(&request.base_checksum, &overlay, request.disk_gib)
            .await
            .map_err(failed(format!("create the overlay of {uuid}")))?;

        self.finish_build(request).await
    }

    async fn copy(&self, request: &CopyRequest) -> Result<Reply, HostError> {
        let new = &request.provision;
        self.check_arch(new.arch)?;
        let uuid = new.instance.uuid;
        copy_overlay(
            self.hypervisor.as_ref(),
            self.resizer.as_ref(),
            &request.source,
            uuid,
            &self.storage_dir,
            request.grow.then_some(new.disk_gib),
        )
        .await
        .map_err(failed(format!("copy {} to {uuid}", request.source.uuid)))?;
        self.finish_build(new).await
    }

    async fn start(&self, instance: &InstanceRef) -> Result<State, HostError> {
        self.hypervisor
            .start(&instance.name, instance.uuid)
            .await
            .map_err(failed(format!("start {}", instance.name)))?;
        Ok(self.observed(instance).await)
    }

    async fn stop(&self, instance: &InstanceRef) -> Result<State, HostError> {
        // The controller stores the observed state, not how the stop went.
        self.hypervisor
            .stop(&instance.name, instance.uuid)
            .await
            .map_err(failed(format!("stop {}", instance.name)))?;
        Ok(self.observed(instance).await)
    }

    async fn reboot(&self, instance: &InstanceRef) -> Result<State, HostError> {
        self.hypervisor
            .reboot(&instance.name, instance.uuid)
            .await
            .map_err(failed(format!("reboot {}", instance.name)))?;
        Ok(self.observed(instance).await)
    }

    async fn remove(&self, instance: &InstanceRef) -> Result<State, HostError> {
        // The files are on this machine, so only this machine can delete
        // them.
        remove_instance(
            self.hypervisor.as_ref(),
            instance,
            &[
                self.overlay_path(instance.uuid),
                self.seed_iso_path(instance.uuid),
            ],
        )
        .await
        .map_err(failed(format!("remove {}", instance.name)))?;
        Ok(State::Stopped)
    }

    async fn redefine(&self, request: &RedefineRequest) -> Result<State, HostError> {
        self.check_arch(request.arch)?;
        let uuid = request.instance.uuid;
        let with_seed_iso = self.seed_present(uuid).await;
        let xml = self.render(&DomainFacts::of(request, &request.instance, with_seed_iso))?;

        let previous = request
            .previous_name
            .as_deref()
            .filter(|name| *name != request.instance.name);
        let Some(previous) = previous else {
            // Same name: libvirt replaces the persistent definition. A
            // running domain takes it at its next start.
            Definer::define(self.hypervisor.as_ref(), &xml)
                .await
                .map_err(failed(format!("define {uuid}")))?;
            return Ok(self.observed(&request.instance).await);
        };

        let old = InstanceRef {
            uuid,
            name: previous.to_owned(),
        };
        let old_xml = self.render(&DomainFacts::of(request, &old, with_seed_iso));
        rename_domain(
            self.hypervisor.as_ref(),
            self.hypervisor.as_ref(),
            &old,
            &xml,
            old_xml,
        )
        .await
        .map_err(failed(format!("rename {uuid}")))?;
        tracing::info!(from = %previous, to = %request.instance.name, uuid = %uuid, "instance renamed");
        Ok(self.observed(&request.instance).await)
    }

    async fn remove_seed(&self, request: &RedefineRequest) -> Result<State, HostError> {
        self.check_arch(request.arch)?;
        let uuid = request.instance.uuid;
        let xml = self.render(&DomainFacts::of(request, &request.instance, false))?;
        detach_seed(self.hypervisor.as_ref(), &xml, &self.seed_iso_path(uuid))
            .await
            .map_err(failed(format!("remove the seed of {uuid}")))?;
        tracing::info!(instance = %request.instance.name, uuid = %uuid, "first boot complete, seed removed");
        Ok(self.observed(&request.instance).await)
    }

    async fn resize_disk(&self, instance: &InstanceRef, disk_gib: u64) -> Result<State, HostError> {
        self.resizer
            .resize_overlay(&self.overlay_path(instance.uuid), disk_gib)
            .await
            .map_err(|error| {
                HostError::failed(format!("resize the disk of {}", instance.uuid), error)
            })?;
        Ok(self.observed(instance).await)
    }
}

/// What the overlay really occupies, not its virtual size. A
/// file that is not there reads as nothing.
fn overlay_bytes(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map_or(0, |meta| meta.blocks() * 512)
}

#[derive(Debug, thiserror::Error)]
enum CopyError {
    #[error("an instance cannot be a copy of itself")]
    SameInstance,
    #[error("read the state of the source")]
    State(#[source] bento_hypervisor::Error),
    #[error("the copy source must be stopped: {name} is {state}")]
    SourceRunning { name: String, state: State },
    #[error("copy the overlay")]
    Copy(#[source] std::io::Error),
    #[error("grow the copied overlay")]
    Grow(#[source] bento_lifecycle::SeamError),
}

/// Copies the overlay of a stopped instance to a new UUID, and grows the copy
/// to `grow_to` GiB when asked. The caller holds the lock of the source, so
/// nothing starts it meanwhile. A failure leaves no file of the copy.
async fn copy_overlay(
    hypervisor: &dyn Hypervisor,
    resizer: &dyn bento_lifecycle::OverlayResizer,
    source: &InstanceRef,
    uuid: InstanceId,
    storage_dir: &Path,
    grow_to: Option<u64>,
) -> Result<(), CopyError> {
    // The clean-up after a failure removes the files of `uuid`.
    if source.uuid == uuid {
        return Err(CopyError::SameInstance);
    }
    // By UUID: a rename can have changed the name since the request.
    let domains = hypervisor.list().await.map_err(CopyError::State)?;
    if let Some(domain) = domains.into_iter().find(|one| one.uuid == source.uuid)
        && domain.state != State::Stopped
    {
        return Err(CopyError::SourceRunning {
            name: domain.name,
            state: domain.state,
        });
    }
    let overlay = overlay_path(storage_dir, uuid);
    bento_lifecycle::copy_file(&overlay_path(storage_dir, source.uuid), &overlay)
        .await
        .map_err(CopyError::Copy)?;
    if let Some(disk_gib) = grow_to
        && let Err(error) = resizer.resize_overlay(&overlay, disk_gib).await
    {
        if let Err(error) = tokio::fs::remove_file(&overlay).await {
            tracing::warn!(path = %overlay.display(), %error, "could not remove a failed copy");
        }
        return Err(CopyError::Grow(error));
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum RemoveError {
    #[error("remove the domain")]
    Domain(#[source] bento_hypervisor::Error),
    #[error("delete {}", paths(.0))]
    Files(Vec<(PathBuf, std::io::Error)>),
}

fn paths(failures: &[(PathBuf, std::io::Error)]) -> String {
    failures
        .iter()
        .map(|(path, error)| format!("{}: {error}", path.display()))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Removes a domain and then its files. It can be run again after any part
/// failed: a domain or file that is already gone is not an error, and the
/// controller keeps the row until this succeeds. The files go
/// only after the domain is undefined, so nothing still writes to them.
///
/// The UUID picks the domain. The name can belong to another instance by the
/// time a failed build is removed.
async fn remove_instance(
    hypervisor: &dyn Hypervisor,
    instance: &InstanceRef,
    files: &[PathBuf],
) -> Result<(), RemoveError> {
    match hypervisor.remove(&instance.name, instance.uuid).await {
        Ok(()) | Err(bento_hypervisor::Error::DomainNotFound(_)) => {}
        Err(error) => return Err(RemoveError::Domain(error)),
    }
    // Try every file, so one bad path does not keep the others on disk.
    let mut failures = Vec::new();
    for path in files {
        match tokio::fs::remove_file(path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => failures.push((path.clone(), error)),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(RemoveError::Files(failures))
    }
}

#[derive(Debug, thiserror::Error)]
enum DetachError {
    #[error("define the domain without the CD-ROM")]
    Define(#[source] bento_hypervisor::Error),
    #[error("delete {}", .0.display())]
    Delete(PathBuf, #[source] std::io::Error),
}

/// Redefines the domain without the seed, then deletes the file.
/// The running guest keeps its device until it stops. Safe to repeat.
async fn detach_seed(definer: &dyn Definer, xml: &str, seed: &Path) -> Result<(), DetachError> {
    definer.define(xml).await.map_err(DetachError::Define)?;
    match tokio::fs::remove_file(seed).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(DetachError::Delete(seed.to_owned(), error)),
    }
}

/// Removes the downloads a crash left. One runner process owns the image
/// directory, so at start none is in flight.
fn sweep_partial_fetches(directory: &Path) -> usize {
    bento_images::stale_downloads(directory)
        .into_iter()
        .filter(|path| std::fs::remove_file(path).is_ok())
        .count()
}

/// Why a runner cannot tell which architecture it serves.
#[derive(Debug, thiserror::Error)]
enum ArchError {
    #[error("read libvirt capabilities")]
    Capabilities(#[source] bento_hypervisor::Error),
    #[error(transparent)]
    Unsupported(#[from] bento_hypervisor::UnsupportedHostArch),
    #[error(
        "libvirt names no host architecture and this binary's ({}) is not supported",
        std::env::consts::ARCH
    )]
    Unknown,
}

/// The architecture libvirt says it runs; the binary's own only when libvirt
/// names none.
async fn libvirt_arch(hypervisor: &Client) -> Result<Arch, ArchError> {
    let capabilities = hypervisor
        .capabilities()
        .await
        .map_err(ArchError::Capabilities)?;
    match bento_hypervisor::host_arch(&capabilities)? {
        Some(arch) => Ok(arch),
        None => Arch::host().ok_or(ArchError::Unknown),
    }
}

pub(crate) async fn run_runner(config: &Path, _args: &[OsString]) -> Result<()> {
    let app = App::new(config).await?;
    let result = runner_inner(&app).await;
    app.close().await;
    result
}

async fn runner_inner(app: &App) -> Result<()> {
    // Validation finishes before the listener starts.
    host_checks(app).await?;
    let hypervisor = app.connect_libvirt().await?;
    // The runner knows its machine ID without the controller's database;
    // the controller stores the same value on its host row.
    let machine_id = bento_hostinfo::read_machine_id().context("read the machine identity")?;
    let hostname = bento_hostinfo::read_hostname();
    let arch = libvirt_arch(&hypervisor).await?;
    let swept = sweep_partial_fetches(Path::new(&app.cfg.image_dir));
    if swept > 0 {
        tracing::info!(swept, "removed downloads that an earlier run left");
    }

    let fence_store = SqliteFence::open(&app.cfg.runner.fence_db)
        .with_context(|| format!("open runner fence database {}", app.cfg.runner.fence_db))?;
    let fence = Arc::new(Fence::new(
        machine_id.clone(),
        Box::new(fence_store),
        FenceConfig {
            max_skew: app.cfg.runner.max_clock_skew.std(),
            ..FenceConfig::default()
        },
    ));
    let accepted_epoch = fence.accepted_epoch()?;
    let local_host = Arc::new(LocalHost {
        hypervisor: hypervisor.clone(),
        fence: fence.clone(),
        machine_id: machine_id.clone(),
        arch,
        hostname,
        storage_dir: PathBuf::from(&app.cfg.storage_dir),
        images: Arc::new(
            bento_images::Store::standalone(&app.cfg.image_dir)
                .with_overlay_dir(&app.cfg.storage_dir),
        ),
        seeds: Arc::new(bento_cloudinit::Builder::default()),
        resizer: Arc::new(bento_lifecycle::QemuImgResizer::default()),
        firewall: Arc::new(bento_network::NftApplier::default()),
        // Bounded to the private range, so convergence never deletes an
        // operator's static route.
        routes: Arc::new(bento_network::IpRouteApplier::new(app.plan.range())),
        firewalld: bento_network::Firewalld::default(),
    });
    let router = bento_runner::server::router(fence, local_host);

    let address =
        bento_config::resolve_listen_addr(&app.cfg.runner.listen).map_err(anyhow::Error::msg)?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    tracing::info!(
        addr = %listener.local_addr()?,
        %machine_id,
        accepted_epoch,
        "runner listening"
    );

    let served = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await;
    hypervisor.close().await?;
    Ok(served?)
}

#[derive(Debug, thiserror::Error)]
enum RenameError {
    #[error("undefine {name}")]
    Undefine {
        name: String,
        #[source]
        source: bento_hypervisor::Error,
    },
    #[error("a rename needs a stopped domain, and {name} is {state}")]
    NotStopped { name: String, state: State },
    #[error("read the state of {name}")]
    State {
        name: String,
        #[source]
        source: bento_hypervisor::Error,
    },
    #[error("define the new name")]
    Define(#[source] bento_hypervisor::Error),
}

/// Renames one stopped domain. libvirt refuses a second domain
/// with the same UUID, so the old name is undefined first with the
/// hypervisor's own `remove`, which touches no file; `Host::remove` would
/// delete the disk. When the new definition fails, `old_xml` goes back, so
/// the instance does not vanish from libvirt while its row names it.
async fn rename_domain(
    hypervisor: &dyn Hypervisor,
    definer: &dyn Definer,
    old: &InstanceRef,
    xml: &str,
    old_xml: Result<String, HostError>,
) -> Result<(), RenameError> {
    let previous = old.name.as_str();
    match hypervisor.state(previous, old.uuid).await {
        Ok(State::Stopped) => hypervisor
            .remove(previous, old.uuid)
            .await
            .map_err(|source| RenameError::Undefine {
                name: previous.to_owned(),
                source,
            })?,
        Ok(state) => {
            return Err(RenameError::NotStopped {
                name: previous.to_owned(),
                state,
            });
        }
        // Nothing is defined under the old name.
        Err(bento_hypervisor::Error::DomainNotFound(_)) => {}
        Err(source) => {
            return Err(RenameError::State {
                name: previous.to_owned(),
                source,
            });
        }
    }
    if let Err(error) = definer.define(xml).await {
        let restored = match old_xml {
            Ok(old_xml) => definer.define(&old_xml).await.map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(restore_error) = restored {
            tracing::error!(
                instance = %previous,
                error = %restore_error,
                "rename failed and the old domain could not be defined again"
            );
        }
        return Err(RenameError::Define(error));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Defines into the shared fake, as libvirt would, and refuses one
    /// name on request so a test can make the new definition fail.
    struct FakeDefiner {
        fake: Arc<bento_hypervisor::Fake>,
        refuse: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl bento_hypervisor::Definer for FakeDefiner {
        async fn define(&self, xml: &str) -> Result<(), bento_hypervisor::Error> {
            let field = |tag: &str| {
                xml.split_once(&format!("<{tag}>"))
                    .and_then(|(_, rest)| rest.split_once(&format!("</{tag}>")))
                    .map(|(value, _)| value.to_owned())
                    .unwrap_or_default()
            };
            let name = field("name");
            if self.refuse == Some(name.as_str()) {
                return Err(bento_hypervisor::Error::Remote(format!("refused {name}")));
            }
            self.fake.set_domain(bento_hypervisor::FakeDomain {
                name,
                uuid: field("uuid").parse().expect("test XML carries a uuid"),
                xml: xml.to_owned(),
                state: State::Stopped,
                autostart: false,
            });
            Ok(())
        }
    }

    fn web() -> InstanceRef {
        InstanceRef {
            uuid: "00000000-0000-0000-0000-0000000000a1".parse().unwrap(),
            name: "web".into(),
        }
    }

    /// Records each growth, or refuses it.
    #[derive(Default)]
    struct FakeResizer {
        refuse: bool,
        calls: std::sync::Mutex<Vec<(PathBuf, u64)>>,
    }

    #[async_trait::async_trait]
    impl bento_lifecycle::OverlayResizer for FakeResizer {
        async fn resize_overlay(
            &self,
            path: &Path,
            disk_gib: u64,
        ) -> Result<(), bento_lifecycle::SeamError> {
            if self.refuse {
                return Err("no space left".into());
            }
            self.calls.lock().unwrap().push((path.to_owned(), disk_gib));
            Ok(())
        }
    }

    /// A storage directory with the disk of [`web`], and the UUID of a clone.
    fn storage_with_web() -> (tempfile::TempDir, PathBuf, InstanceId) {
        let storage = tempfile::tempdir().unwrap();
        let disk = overlay_path(storage.path(), web().uuid);
        std::fs::write(&disk, b"guest data").unwrap();
        (storage, disk, InstanceId::from_u128(0xb2))
    }

    #[tokio::test]
    async fn a_copy_has_the_disk_of_its_source_and_only_the_copy_grows() {
        let (storage, disk, clone) = storage_with_web();
        let fake = bento_hypervisor::Fake::default();
        fake.set_domain(domain("web", State::Stopped));
        let resizer = FakeResizer::default();

        copy_overlay(&fake, &resizer, &web(), clone, storage.path(), Some(30))
            .await
            .unwrap();

        let copied = overlay_path(storage.path(), clone);
        assert_eq!(std::fs::read(&copied).unwrap(), b"guest data");
        assert_eq!(std::fs::read(&disk).unwrap(), b"guest data");
        assert_eq!(*resizer.calls.lock().unwrap(), [(copied, 30)]);
    }

    #[tokio::test]
    async fn a_copy_of_a_running_source_is_refused_even_under_a_new_name() {
        // The source was renamed and started after the controller looked.
        let (storage, _, clone) = storage_with_web();
        let fake = bento_hypervisor::Fake::default();
        fake.set_domain(domain("renamed", State::Running));

        let error = copy_overlay(
            &fake,
            &FakeResizer::default(),
            &web(),
            clone,
            storage.path(),
            None,
        )
        .await
        .unwrap_err();

        assert!(matches!(error, CopyError::SourceRunning { .. }), "{error}");
        assert!(!overlay_path(storage.path(), clone).exists());
    }

    #[tokio::test]
    async fn a_failed_copy_leaves_no_file_and_keeps_the_source() {
        let (storage, disk, clone) = storage_with_web();
        let fake = bento_hypervisor::Fake::default();
        let resizer = FakeResizer {
            refuse: true,
            ..FakeResizer::default()
        };

        let grow = copy_overlay(&fake, &resizer, &web(), clone, storage.path(), Some(30)).await;
        assert!(matches!(grow, Err(CopyError::Grow(_))), "{grow:?}");
        assert!(!overlay_path(storage.path(), clone).exists());

        // A copy onto itself would end in the clean-up of its own source.
        let same = copy_overlay(&fake, &resizer, &web(), web().uuid, storage.path(), None).await;
        assert!(matches!(same, Err(CopyError::SameInstance)), "{same:?}");
        assert_eq!(std::fs::read(&disk).unwrap(), b"guest data");
    }

    #[tokio::test]
    async fn a_remove_leaves_another_instance_that_has_the_name() {
        let storage = tempfile::tempdir().unwrap();
        let fake = bento_hypervisor::Fake::default();
        fake.set_domain(domain("web", State::Running));
        let other = InstanceRef {
            uuid: InstanceId::from_u128(0xb2),
            name: "web".into(),
        };
        let overlay = overlay_path(storage.path(), other.uuid);
        std::fs::write(&overlay, b"half a copy").unwrap();

        remove_instance(&fake, &other, std::slice::from_ref(&overlay))
            .await
            .unwrap();

        assert!(fake.domain("web").is_some());
        assert!(!overlay.exists());
    }

    fn domain(name: &str, state: State) -> bento_hypervisor::FakeDomain {
        bento_hypervisor::FakeDomain {
            name: name.to_owned(),
            uuid: "00000000-0000-0000-0000-0000000000a1".parse().unwrap(),
            xml: format!("<name>{name}</name><uuid>00000000-0000-0000-0000-0000000000a1</uuid>"),
            state,
            autostart: false,
        }
    }

    #[test]
    fn a_runner_refuses_a_guest_of_another_architecture() {
        assert!(check_arch(Arch::Aarch64, Arch::Aarch64).is_ok());
        let error = check_arch(Arch::Aarch64, Arch::X86_64).unwrap_err();
        assert!(matches!(
            error,
            HostError::WrongArch {
                host: Arch::Aarch64,
                requested: Arch::X86_64
            }
        ));
    }

    fn xml(name: &str) -> String {
        format!("<name>{name}</name><uuid>00000000-0000-0000-0000-0000000000a1</uuid>")
    }

    #[tokio::test]
    async fn a_remove_with_no_domain_still_removes_the_files() {
        // A crash between the domain remove and the unlink leaves files
        // and no domain. The retry must finish the job.
        let storage = tempfile::tempdir().unwrap();
        let overlay = storage
            .path()
            .join("00000000-0000-0000-0000-0000000000a1.qcow2");
        let seed = storage
            .path()
            .join("00000000-0000-0000-0000-0000000000a1-seed.iso");
        std::fs::write(&overlay, b"guest data").unwrap();
        let fake = bento_hypervisor::Fake::default();

        remove_instance(&fake, &web(), &[overlay.clone(), seed.clone()])
            .await
            .unwrap();

        assert!(!overlay.exists());
        // A missing seed image is fine: the first boot may have removed it.
        assert!(!seed.exists());
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_removed_fails_the_remove() {
        let storage = tempfile::tempdir().unwrap();
        // A directory cannot be unlinked as a file.
        let overlay = storage
            .path()
            .join("00000000-0000-0000-0000-0000000000a1.qcow2");
        std::fs::create_dir(&overlay).unwrap();
        let seed = storage
            .path()
            .join("00000000-0000-0000-0000-0000000000a1-seed.iso");
        std::fs::write(&seed, b"seed").unwrap();
        let fake = bento_hypervisor::Fake::default();
        fake.set_domain(domain("web", State::Stopped));

        let error = remove_instance(&fake, &web(), &[overlay.clone(), seed.clone()])
            .await
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("00000000-0000-0000-0000-0000000000a1.qcow2"),
            "{error}"
        );
        assert!(fake.domain("web").is_none());
        // The other file still went.
        assert!(!seed.exists());
    }

    #[test]
    fn the_start_sweep_removes_only_partial_downloads() {
        let directory = tempfile::tempdir().unwrap();
        let orphan = directory.path().join("download-1234");
        let image = directory.path().join("sha256-00.qcow2");
        std::fs::write(&orphan, b"half").unwrap();
        std::fs::write(&image, b"whole").unwrap();

        assert_eq!(sweep_partial_fetches(directory.path()), 1);

        assert!(!orphan.exists());
        assert!(image.exists());
        // A directory that is not there is not an error.
        assert_eq!(sweep_partial_fetches(&directory.path().join("none")), 0);
    }

    #[tokio::test]
    async fn a_rename_keeps_the_disk() {
        // A rename once went through `RemoveInstance` and deleted the
        // overlay.
        let storage = tempfile::tempdir().unwrap();
        let overlay = storage
            .path()
            .join("00000000-0000-0000-0000-0000000000a1.qcow2");
        std::fs::write(&overlay, b"guest data").unwrap();
        let fake = Arc::new(bento_hypervisor::Fake::default());
        fake.set_domain(domain("web", State::Stopped));
        let definer = FakeDefiner {
            fake: fake.clone(),
            refuse: None,
        };

        rename_domain(fake.as_ref(), &definer, &web(), &xml("api"), Ok(xml("web")))
            .await
            .unwrap();

        assert!(fake.domain("web").is_none());
        assert_eq!(
            fake.domain("api").unwrap().uuid.to_string(),
            "00000000-0000-0000-0000-0000000000a1"
        );
        assert_eq!(std::fs::read(&overlay).unwrap(), b"guest data");
    }

    #[tokio::test]
    async fn a_rename_of_a_running_domain_is_refused() {
        let fake = Arc::new(bento_hypervisor::Fake::default());
        fake.set_domain(domain("web", State::Running));
        let definer = FakeDefiner {
            fake: fake.clone(),
            refuse: None,
        };

        let error = rename_domain(fake.as_ref(), &definer, &web(), &xml("api"), Ok(xml("web")))
            .await
            .unwrap_err();

        assert!(matches!(error, RenameError::NotStopped { .. }), "{error}");
        assert!(fake.domain("web").is_some());
        assert!(fake.domain("api").is_none());
    }

    #[tokio::test]
    async fn a_failed_rename_puts_the_old_domain_back() {
        let fake = Arc::new(bento_hypervisor::Fake::default());
        fake.set_domain(domain("web", State::Stopped));
        let definer = FakeDefiner {
            fake: fake.clone(),
            refuse: Some("api"),
        };

        assert!(
            rename_domain(fake.as_ref(), &definer, &web(), &xml("api"), Ok(xml("web")))
                .await
                .is_err()
        );

        assert!(fake.domain("web").is_some());
        assert!(fake.domain("api").is_none());
    }

    #[tokio::test]
    async fn detaching_the_seed_redefines_the_domain_and_deletes_the_file() {
        let storage = tempfile::tempdir().unwrap();
        let seed = storage.path().join("seed.iso");
        std::fs::write(&seed, b"keys").unwrap();
        let fake = Arc::new(bento_hypervisor::Fake::default());
        fake.set_domain(domain("web", State::Running));
        let definer = FakeDefiner {
            fake: fake.clone(),
            refuse: None,
        };

        detach_seed(&definer, &xml("web"), &seed).await.unwrap();

        assert!(!seed.exists());
        // A repeat after the file is gone still succeeds.
        detach_seed(&definer, &xml("web"), &seed).await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_redefine_keeps_the_seed_for_the_next_poll() {
        let storage = tempfile::tempdir().unwrap();
        let seed = storage.path().join("seed.iso");
        std::fs::write(&seed, b"keys").unwrap();
        let fake = Arc::new(bento_hypervisor::Fake::default());
        let definer = FakeDefiner {
            fake,
            refuse: Some("web"),
        };

        let error = detach_seed(&definer, &xml("web"), &seed).await.unwrap_err();

        assert!(matches!(error, DetachError::Define(_)));
        assert!(seed.exists());
    }
}
