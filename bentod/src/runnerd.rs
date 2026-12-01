//! The runner service for this machine (MULTI-NODE 10.2, 11).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use bento_hypervisor::{Client, DomainSampler, Hypervisor};
use bento_network::InterfaceFlag;
use bento_runner::{
    Capabilities, CpuTimeSample, Domain, DomainUsage, Fence, Health, Host, HostError, HostSample,
    ImageRequest, InstanceRef, Inventory, PROTOCOL_VERSION, RedefineRequest, Reply, Samples,
    SqliteFence,
};
use bento_types::{ImageSource, InstanceId, State};

use crate::setup::{App, host_checks, shutdown_signal};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;

/// The host operations used by the runner protocol.
struct LocalHost {
    hypervisor: Arc<Client>,
    fence: Arc<Fence>,
    machine_id: String,
    hostname: String,
    storage_dir: PathBuf,
    /// Applies the whole nftables table in one transaction (SPEC 6.3).
    firewall: Arc<dyn bento_network::Applier>,
    /// Applies guest routes and the proxy ARP flag (MULTI-NODE 8.2, 8.3).
    routes: Arc<dyn bento_network::RouteApplier>,
    /// Fetches image versions and makes overlays from them. It has no
    /// allowlist: a runner knows its own machine, not the deployment
    /// (MULTI-NODE 11.2).
    images: Arc<bento_images::Store>,
    /// Writes the cloud-init seed image (SPEC 5.2).
    seeds: Arc<bento_cloudinit::Builder>,
    /// Grows an overlay with `qemu-img` (SPEC 11.1).
    resizer: Arc<dyn bento_lifecycle::OverlayResizer>,
}

impl LocalHost {
    fn overlay_path(&self, uuid: InstanceId) -> PathBuf {
        self.storage_dir.join(format!("{uuid}.qcow2"))
    }

    /// The seed image, which exists only until the first boot has read it
    /// (SPEC 5.2).
    fn seed_iso_path(&self, uuid: InstanceId) -> PathBuf {
        self.storage_dir.join(format!("{uuid}-seed.iso"))
    }

    /// Renders the domain of one instance with this machine's own paths.
    /// The controller sends facts and never paths, because only this
    /// machine knows where its storage is (MULTI-NODE 11.5).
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
        .map_err(|error| HostError::new(format!("domain xml for {uuid}: {error}")))
    }
}

/// A runner builds only guests of its own architecture (MULTI-NODE 12).
fn check_arch(requested: bento_types::Arch) -> Result<(), HostError> {
    match bento_types::Arch::host() {
        Some(host) if host == requested => Ok(()),
        Some(host) => Err(HostError::new(format!(
            "this machine is {host}, the request is for {requested}"
        ))),
        None => Err(HostError::new(
            "this machine's architecture is not supported",
        )),
    }
}

/// What [`LocalHost::render`] needs, shared by a provision and a redefine.
struct DomainFacts<'a> {
    instance: &'a InstanceRef,
    vcpu: u32,
    memory_mib: u64,
    nested: bool,
    ksm: bool,
    network: &'a str,
    mac: bento_types::MacAddr,
    arch: bento_types::Arch,
    with_seed_iso: bool,
}

#[async_trait::async_trait]
impl Host for LocalHost {
    async fn health(&self) -> Result<Health, HostError> {
        let accepted_epoch = self.fence.accepted_epoch().map_err(HostError::new)?;
        Ok(Health {
            protocol_version: PROTOCOL_VERSION,
            machine_id: self.machine_id.clone(),
            hostname: self.hostname.clone(),
            accepted_epoch,
            boot_id: bento_hostinfo::read_boot_id().unwrap_or_default(),
        })
    }

    async fn capabilities(&self) -> Result<Capabilities, HostError> {
        let memory = bento_hostinfo::read_memory()
            .map_err(|error| HostError::new(format!("read host memory: {error}")))?;
        let storage = bento_hostinfo::disk_usage(&self.storage_dir).map_err(|error| {
            HostError::new(format!(
                "read storage volume at {}: {error}",
                self.storage_dir.display()
            ))
        })?;
        Ok(Capabilities {
            arch: bento_types::Arch::host()
                .ok_or_else(|| HostError::new("this machine's architecture is not supported"))?,
            cpu_count: u64::try_from(bento_hostinfo::cpu_count())
                .map_err(|error| HostError::new(format!("read processor count: {error}")))?,
            memory_total_mib: memory.total / MIB,
            storage_total_gib: storage.total / GIB,
            storage_available_gib: storage.available / GIB,
            // The libvirt client does not expose a version call. This text
            // states which existing client path the runner uses.
            hypervisor_version: "libvirt local RPC".to_owned(),
        })
    }

    async fn inventory(&self) -> Result<Inventory, HostError> {
        let domains = self
            .hypervisor
            .list()
            .await
            .map_err(HostError::new)?
            .into_iter()
            .map(|domain| Domain {
                uuid: domain.uuid,
                name: domain.name,
                state: domain.state,
            })
            .collect();
        Ok(Inventory { domains })
    }

    async fn sample(&self) -> Result<Samples, HostError> {
        // A machine that cannot read one figure still reports the rest.
        // A chart with a gap is worth more than no chart at all, and the
        // controller already treats a missing processor reading as "no
        // point yet" (SPEC 14.4).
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
        for domain in self.hypervisor.list().await.map_err(HostError::new)? {
            // A domain that is not running has no sample, and one
            // libvirt failure must not cost the reading of the rest.
            let sample = match self.hypervisor.sample(&domain.name).await {
                Ok(Some(sample)) => sample,
                Ok(None) => continue,
                Err(error) => {
                    tracing::debug!(name = %domain.name, %error, "sample: reading a domain");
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
        check_arch(image.arch)?;
        // A held version is kept: overlays are backed by it (SPEC 5.1).
        // Otherwise the source is fetched as it is now, and a new build
        // lands beside the old one.
        let source = ImageSource {
            arch: image.arch,
            url: image.url.clone(),
            pinned: image.pinned.clone(),
        };
        let fetched = self
            .images
            .ensure(&source, image.have.as_ref())
            .await
            .map_err(|error| HostError::new(bento_types::error_chain(&error)))?;
        Ok(Reply::ImageReady {
            name: image.name.clone(),
            arch: image.arch,
            checksum: fetched.checksum,
            already_present: fetched.already_present,
            size: fetched.size,
            virtual_size: fetched.virtual_size,
        })
    }

    async fn apply_network(
        &self,
        network: &bento_network::MachineNetwork,
    ) -> Result<Reply, HostError> {
        // Checked before anything is applied. A wrong next hop or a slot
        // owned twice produces a black hole that looks exactly like a
        // healthy machine, so it must not reach the kernel
        // (MULTI-NODE 8.3).
        network.check().map_err(HostError::new)?;

        // The order matters and is the order of MULTI-NODE 8.3: the
        // bridge exists, then the route to a remote slot exists, and only
        // then does proxy ARP answer for an address in that slot. A proxy
        // ARP answer without a usable route is a convincing black hole:
        // the guest gets a MAC and sends the frame, and this machine has
        // nowhere to forward it.
        let networks = network.networks();
        for user in &networks {
            let xml = user.xml().map_err(HostError::new)?;
            crate::adapters::NetworkEnsurer::ensure_network(
                self.hypervisor.as_ref(),
                &user.name,
                &xml,
            )
            .await
            .map_err(|error| HostError::new(format!("network {}: {error}", user.name)))?;
        }

        let desired = network.routes().map_err(HostError::new)?;
        let converged = bento_network::converge(self.routes.as_ref(), &desired)
            .await
            .map_err(HostError::new)?;

        for bridge in network.proxy_arp_bridges() {
            // User bridges only, never host-wide (MULTI-NODE 8.3).
            for flag in [InterfaceFlag::Forwarding, InterfaceFlag::ProxyArp] {
                self.routes
                    .enable_interface_flag(&bridge, flag)
                    .await
                    .map_err(|error| HostError::new(format!("{bridge} {flag:?}: {error}")))?;
            }
        }

        let ruleset = network.ruleset();
        bento_network::reload(self.firewall.as_ref(), &ruleset)
            .await
            .map_err(HostError::new)?;

        // Only once guest traffic crosses machines. Before that, nothing
        // is forwarded from off-machine and another table's forward
        // policy cannot hide anything (MULTI-NODE 8.4).
        if !network.remote_slots.is_empty() {
            match bento_network::NftApplier::default()
                .foreign_forward_filters()
                .await
            {
                Ok(tables) if !tables.is_empty() => tracing::warn!(
                    tables = tables.join(", "),
                    "another nftables table filters the forward hook; Bento cannot \
                     accept what it rejects. A guest of another machine that cannot \
                     be reached looks like a missing route. See DEPLOYING.md, \
                     \"the host firewall\""
                ),
                Ok(_) => {}
                Err(error) => {
                    tracing::debug!(%error, "could not read the other forward filters")
                }
            }
        }

        tracing::info!(
            bridges = networks.len(),
            added = converged.added.len(),
            removed = converged.removed.len(),
            unchanged = converged.unchanged,
            "runner: network applied"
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
        check_arch(request.arch)?;
        let uuid = request.instance.uuid;
        let overlay = self.overlay_path(uuid);
        let seed_iso = self.seed_iso_path(uuid);

        // The same order and the same unwinding as a create on the
        // controller's own machine (SPEC 11.1): each step undoes what the
        // ones before it made, so a failure leaves no half-built instance
        // for the next attempt to trip over.
        self.images
            .create_overlay(&request.base_checksum, &overlay, request.disk_gib)
            .await
            .map_err(|error| HostError::new(format!("overlay for {uuid}: {error}")))?;

        if let Err(error) = self.seeds.build(&request.seed, &seed_iso).await {
            self.unwind_provision(&overlay, None).await;
            return Err(HostError::new(format!("seed image for {uuid}: {error}")));
        }

        let xml = self.render(&DomainFacts {
            instance: &request.instance,
            vcpu: request.vcpu,
            memory_mib: request.memory_mib,
            nested: request.nested,
            ksm: request.ksm,
            network: &request.network,
            mac: request.mac,
            arch: request.arch,
            with_seed_iso: true,
        });
        let xml = match xml {
            Ok(xml) => xml,
            Err(error) => {
                self.unwind_provision(&overlay, Some(&seed_iso)).await;
                return Err(error);
            }
        };

        // `create` defines and starts in one call; `define` leaves the
        // domain stopped. A create asks for a running instance, and a
        // restore of a desired-stopped one does not (SPEC 11.2).
        let defined = if request.start {
            bento_hypervisor::Hypervisor::create(self.hypervisor.as_ref(), &xml).await
        } else {
            bento_hypervisor::Definer::define(self.hypervisor.as_ref(), &xml).await
        };
        if let Err(error) = defined {
            self.unwind_provision(&overlay, Some(&seed_iso)).await;
            return Err(HostError::new(format!("define {uuid}: {error}")));
        }

        let state = self.observed(&request.instance).await?;
        tracing::info!(
            instance = %request.instance.name,
            uuid = %uuid,
            state = state.as_str(),
            "runner: instance provisioned"
        );
        Ok(Reply::Provisioned { state })
    }

    async fn start(&self, instance: &InstanceRef) -> Result<State, HostError> {
        self.hypervisor
            .start(&instance.name)
            .await
            .map_err(HostError::new)?;
        self.observed(instance).await
    }

    async fn stop(&self, instance: &InstanceRef) -> Result<State, HostError> {
        // The stop result says how it stopped, gracefully or forced. The
        // controller stores observed state, not the manner of it, so the
        // observed state is what travels back (SPEC 11.2).
        self.hypervisor
            .stop(&instance.name)
            .await
            .map_err(HostError::new)?;
        self.observed(instance).await
    }

    async fn reboot(&self, instance: &InstanceRef) -> Result<State, HostError> {
        self.hypervisor
            .reboot(&instance.name)
            .await
            .map_err(HostError::new)?;
        self.observed(instance).await
    }

    async fn remove(&self, instance: &InstanceRef) -> Result<State, HostError> {
        // The disk and the seed image live on this machine, so this is the
        // only place that can delete them. Leaving them behind would fill
        // the machine with the disks of instances that no longer exist.
        remove_instance(
            self.hypervisor.as_ref(),
            &instance.name,
            &[
                self.overlay_path(instance.uuid),
                self.seed_iso_path(instance.uuid),
            ],
        )
        .await?;
        // The domain is gone, so there is nothing left to observe. A
        // removed instance reads as stopped, which is what the controller
        // records for a domain that no longer runs.
        Ok(State::Stopped)
    }

    async fn redefine(&self, request: &RedefineRequest) -> Result<State, HostError> {
        check_arch(request.arch)?;
        let uuid = request.instance.uuid;
        // The seed image stays until the first boot finishes (SPEC 5.2).
        // It is on this machine, so this machine decides whether the
        // drive stays attached.
        let with_seed_iso = tokio::fs::try_exists(self.seed_iso_path(uuid))
            .await
            .unwrap_or(false);
        let facts = |instance| DomainFacts {
            instance,
            vcpu: request.vcpu,
            memory_mib: request.memory_mib,
            nested: request.nested,
            ksm: request.ksm,
            network: &request.network,
            mac: request.mac,
            arch: request.arch,
            with_seed_iso,
        };
        let xml = self.render(&facts(&request.instance))?;

        let previous = request
            .previous_name
            .as_deref()
            .filter(|name| *name != request.instance.name);
        let Some(previous) = previous else {
            // Same name: libvirt replaces the persistent definition in
            // place. A running domain takes it at its next start
            // (SPEC 11.1).
            bento_hypervisor::Definer::define(self.hypervisor.as_ref(), &xml)
                .await
                .map_err(|error| HostError::new(format!("define {uuid}: {error}")))?;
            return self.observed(&request.instance).await;
        };

        let old = InstanceRef {
            uuid,
            name: previous.to_owned(),
        };
        let old_xml = self.render(&facts(&old));
        rename_domain(
            self.hypervisor.as_ref(),
            self.hypervisor.as_ref(),
            previous,
            &xml,
            old_xml,
        )
        .await
        .map_err(|error| HostError::new(format!("rename {uuid}: {error}")))?;
        tracing::info!(
            from = %previous,
            to = %request.instance.name,
            uuid = %uuid,
            "runner: instance renamed"
        );
        self.observed(&request.instance).await
    }

    async fn resize_disk(&self, instance: &InstanceRef, disk_gib: u64) -> Result<State, HostError> {
        // The overlay is a file on this machine, so the grow runs here
        // and not on the controller (SPEC 11.1, MULTI-NODE 11.5).
        self.resizer
            .resize_overlay(&self.overlay_path(instance.uuid), disk_gib)
            .await
            .map_err(|error| HostError::new(format!("resize disk {}: {error}", instance.uuid)))?;
        self.observed(instance).await
    }
}

impl LocalHost {
    /// What libvirt says about a domain after the runner acted on it.
    ///
    /// The runner reports what it saw rather than what it intended, so
    /// the controller never records a state that did not happen
    /// (SPEC 11.2). A domain that vanished between the action and this
    /// read is reported as stopped, not as an error: the action itself
    /// succeeded.
    async fn observed(&self, instance: &InstanceRef) -> Result<State, HostError> {
        match self.hypervisor.state(&instance.name).await {
            Ok(state) => Ok(state),
            Err(_) => Ok(State::Stopped),
        }
    }

    /// Removes what a half-built or removed instance left on disk.
    ///
    /// Every failure here is logged and none is returned. The caller is
    /// already reporting why the instance could not be built, and a
    /// second error about the cleanup would replace the reason with a
    /// consequence. A file that survives is visible in `reconcile`.
    async fn unwind_provision(&self, overlay: &Path, seed_iso: Option<&Path>) {
        for path in [Some(overlay), seed_iso].into_iter().flatten() {
            match tokio::fs::remove_file(path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(
                    path = %path.display(),
                    %error,
                    "runner: could not remove the file of an instance that is gone"
                ),
            }
        }
    }
}

/// Reads a `sha256-<hex>` or `sha256:<hex>` content address.
/// The space an overlay really occupies, not its virtual size. A qcow2
/// overlay is thin, so the two differ by a lot (SPEC 19). A file that is
/// not there yet reads as nothing rather than as a failure.
fn overlay_bytes(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map_or(0, |meta| meta.blocks() * 512)
}

/// Removes a domain and then its files, and can be run again after any
/// part of it failed (MULTI-NODE 14.2).
///
/// A domain that is already gone is not an error: an earlier attempt may
/// have removed it and stopped before the unlink. A file that is already
/// gone is not an error either. Any other unlink failure is returned, so
/// the controller keeps the row and the delete is retried, instead of
/// forgetting a disk it can no longer find. The files go only after the
/// domain is undefined, so nothing can still be writing to them.
async fn remove_instance(
    hypervisor: &dyn Hypervisor,
    name: &str,
    files: &[PathBuf],
) -> Result<(), HostError> {
    match hypervisor.remove(name).await {
        Ok(()) | Err(bento_hypervisor::Error::DomainNotFound(_)) => {}
        Err(error) => return Err(HostError::new(error)),
    }
    // Try every file even when one fails, so one bad path does not keep
    // the other file on disk.
    let mut failures = Vec::new();
    for path in files {
        match tokio::fs::remove_file(path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => failures.push(format!("remove {}: {error}", path.display())),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(HostError::new(failures.join("; ")))
    }
}

/// Removes the temporary downloads that a crash left behind. One runner
/// process owns the image directory, so at start none is in flight
/// (MULTI-NODE 14.2). Returns how many files went.
fn sweep_partial_fetches(directory: &Path) -> usize {
    bento_images::stale_downloads(directory)
        .into_iter()
        .filter(|path| std::fs::remove_file(path).is_ok())
        .count()
}

pub(crate) async fn run_runner(config: &Path, _args: &[OsString]) -> Result<()> {
    let app = App::new(config).await?;
    let result = runner_inner(&app).await;
    app.close().await;
    result
}

async fn runner_inner(app: &App) -> Result<()> {
    // Validation must finish before the management listener starts
    // (MULTI-NODE 11.1).
    host_checks(app).await?;
    let hypervisor = app.connect_libvirt().await?;
    // A runner knows which machine it is without asking anybody. It does
    // not open the controller's database: that database lives on the
    // controller, and a runner has no copy of it (MULTI-NODE 11.2). The
    // controller stores this same value on its host row, which is how the
    // two agree on identity (MULTI-NODE 16).
    let machine_id = bento_hostinfo::read_machine_id()
        .map_err(|error| anyhow::anyhow!("machine identity: {error}"))?;
    let hostname = bento_hostinfo::read_hostname();
    let swept = sweep_partial_fetches(Path::new(&app.cfg.image_dir));
    if swept > 0 {
        tracing::info!(swept, "runner: removed downloads that an earlier run left");
    }

    let fence_store = SqliteFence::open(&app.cfg.runner.fence_db)
        .with_context(|| format!("open runner fence database {}", app.cfg.runner.fence_db))?;
    let fence = Arc::new(
        Fence::new(machine_id.clone(), Box::new(fence_store))
            .with_max_skew(app.cfg.runner.max_clock_skew.std()),
    );
    let accepted_epoch = fence.accepted_epoch()?;
    let local_host = Arc::new(LocalHost {
        hypervisor: hypervisor.clone(),
        fence: fence.clone(),
        machine_id,
        hostname,
        storage_dir: PathBuf::from(&app.cfg.storage_dir),
        images: Arc::new(bento_images::Store::standalone(&app.cfg.image_dir)),
        seeds: Arc::new(bento_cloudinit::Builder::default()),
        resizer: Arc::new(bento_lifecycle::QemuImgResizer::default()),
        firewall: Arc::new(bento_network::NftApplier::default()),
        // Bounded to the private range, so convergence never deletes an
        // operator's static route (MULTI-NODE 8.2).
        routes: Arc::new(bento_network::IpRouteApplier::new(app.plan.range())),
    });
    let logged_machine_id = local_host.machine_id.clone();
    let router = bento_runner::server::router(fence, local_host);

    let address =
        bento_config::resolve_listen_addr(&app.cfg.runner.listen).map_err(anyhow::Error::msg)?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    let bound = listener.local_addr()?;
    tracing::info!(
        addr = %bound,
        machine_id = %logged_machine_id,
        accepted_epoch,
        "runner listening"
    );

    let serve_result = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await;
    hypervisor.close().await?;
    Ok(serve_result?)
}

/// Renames one stopped domain on this machine (MULTI-NODE 11.5).
///
/// libvirt refuses a second domain with the same UUID, so this undefines
/// the old name first. It uses the hypervisor's own `remove`, which
/// undefines the domain and its NVRAM and touches no other file. It must
/// never use `Host::remove`, which also deletes the disk. When the new
/// definition fails, it puts `old_xml` back, so the instance does not
/// vanish from libvirt while its row still names it.
async fn rename_domain(
    hypervisor: &dyn Hypervisor,
    definer: &dyn bento_hypervisor::Definer,
    previous: &str,
    xml: &str,
    old_xml: Result<String, HostError>,
) -> Result<(), String> {
    match hypervisor.state(previous).await {
        Ok(State::Stopped) => hypervisor
            .remove(previous)
            .await
            .map_err(|error| format!("undefine {previous}: {error}"))?,
        Ok(state) => {
            return Err(format!(
                "a rename needs a stopped domain, and {previous} is {state} (SPEC 7.3)"
            ));
        }
        // Nothing is defined under the old name, so there is nothing to
        // undefine.
        Err(bento_hypervisor::Error::DomainNotFound(_)) => {}
        Err(error) => return Err(format!("state of {previous}: {error}")),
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
                "runner: rename failed and the old domain could not be defined again"
            );
        }
        return Err(format!("define the new name: {error}"));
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

    fn domain(name: &str, state: State) -> bento_hypervisor::FakeDomain {
        bento_hypervisor::FakeDomain {
            name: name.to_owned(),
            uuid: "00000000-0000-0000-0000-0000000000a1".parse().unwrap(),
            xml: format!("<name>{name}</name><uuid>00000000-0000-0000-0000-0000000000a1</uuid>"),
            state,
            autostart: false,
        }
    }

    fn xml(name: &str) -> String {
        format!("<name>{name}</name><uuid>00000000-0000-0000-0000-0000000000a1</uuid>")
    }

    #[tokio::test]
    async fn a_remove_with_no_domain_still_removes_the_files() {
        // A crash between the domain remove and the unlink leaves files
        // and no domain. The retry must finish the job (MULTI-NODE 14.2).
        let storage = tempfile::tempdir().unwrap();
        let overlay = storage
            .path()
            .join("00000000-0000-0000-0000-0000000000a1.qcow2");
        let seed = storage
            .path()
            .join("00000000-0000-0000-0000-0000000000a1-seed.iso");
        std::fs::write(&overlay, b"guest data").unwrap();
        let fake = bento_hypervisor::Fake::default();

        remove_instance(&fake, "web", &[overlay.clone(), seed.clone()])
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

        let error = remove_instance(&fake, "web", &[overlay.clone(), seed.clone()])
            .await
            .unwrap_err();

        assert!(
            error
                .0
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
        // The bug this test exists for: a rename on a runner went through
        // `RemoveInstance`, which deleted the overlay (MULTI-NODE 11.5).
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

        rename_domain(fake.as_ref(), &definer, "web", &xml("api"), Ok(xml("web")))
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

        let error = rename_domain(fake.as_ref(), &definer, "web", &xml("api"), Ok(xml("web")))
            .await
            .unwrap_err();

        assert!(error.contains("stopped"), "{error}");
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
            rename_domain(fake.as_ref(), &definer, "web", &xml("api"), Ok(xml("web")))
                .await
                .is_err()
        );

        assert!(fake.domain("web").is_some());
        assert!(fake.domain("api").is_none());
    }
}
