//! Shared bootstrap for the subcommands: configuration, logging, the store,
//! the libvirt connection, and the lifecycle manager.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use bento_config::Config;
use bento_hypervisor::Client;
use bento_images::Store as ImageStore;
use bento_lifecycle::Manager;
use bento_network::Plan;
use bento_store::Store;
use bento_types::{Capacity, HostId};

use crate::adapters::{ImageDb, LifecycleStore};

/// What every subcommand needs: configuration, the address plan, the database.
pub(crate) struct App {
    pub(crate) cfg: Config,
    pub(crate) plan: Plan,
    pub(crate) store: Store,
}

/// Loads the configuration without opening the database.
pub(crate) fn load_config(config_path: &Path) -> Result<Config> {
    let cfg = Config::load(config_path)?;
    // Retired keys load with a warning.
    for key in &cfg.retired_keys {
        tracing::warn!(key, "retired configuration key has no effect; remove it");
    }
    Ok(cfg)
}

impl App {
    /// Loads the configuration and opens the database, which applies any
    /// migration this build adds.
    pub(crate) async fn new(config_path: &Path) -> Result<Self> {
        let cfg = load_config(config_path)?;
        let plan = Plan::from_prefix(cfg.private_range)?;
        let store = Store::open(&cfg.db_path)
            .await
            .with_context(|| format!("open database {}", cfg.db_path))?;
        tracing::info!(
            path = %cfg.db_path,
            note = "back it up with `bentod dump-db`, never with a file copy",
            "database open"
        );
        Ok(Self { cfg, plan, store })
    }

    pub(crate) async fn close(self) {
        if let Err(error) = self.store.close().await {
            tracing::warn!(%error, "closing database");
        }
    }

    /// Dials libvirtd on the socket named by the configured URI.
    pub(crate) async fn connect_libvirt(&self) -> Result<Arc<Client>> {
        Ok(Arc::new(
            Client::connect(Some(&bento_preflight::libvirt_socket_path(
                &self.cfg.libvirt_uri,
            )))
            .await?,
        ))
    }

    /// Records each configured runner's endpoint and underlay.
    pub(crate) async fn register_runners(&self) -> Result<()> {
        for runner in &self.cfg.runners {
            // Validated at load; a failure here is a bug.
            let underlay = runner
                .underlay_address()
                .with_context(|| format!("runner {:?}", runner.name))?;
            self.store
                .register_runner(&runner.name, &runner.endpoint, underlay.to_string())
                .await
                .with_context(|| format!("register runner {:?}", runner.name))?;
        }
        Ok(())
    }

    /// Returns the content-addressed image store over the database.
    pub(crate) fn image_store(&self, host_id: HostId) -> Arc<ImageStore> {
        Arc::new(
            ImageStore::new(
                &self.cfg.image_dir,
                ImageDb {
                    store: self.store.clone(),
                    host_id,
                },
            )
            .with_overlay_dir(&self.cfg.storage_dir),
        )
    }

    /// The host row of this machine, keyed by its machine ID.
    pub(crate) async fn local_host(&self) -> Result<bento_types::Host> {
        let machine_id = bento_hostinfo::read_machine_id().context("read the machine ID")?;
        self.store
            .ensure_host(
                machine_id,
                bento_hostinfo::read_hostname(),
                &self.cfg.libvirt_uri,
            )
            .await
            .context("record this machine's host row")
    }

    /// Builds the lifecycle manager over the given hypervisor connection.
    pub(crate) fn manager(&self, hypervisor: Arc<Client>, host_id: HostId) -> Result<Arc<Manager>> {
        self.manager_with_runners(hypervisor, host_id, None)
    }

    /// Builds the lifecycle manager. `runners` lets it send work to another
    /// machine; only `serve` holds the controller lease, so only
    /// `serve` passes it.
    pub(crate) fn manager_with_runners(
        &self,
        hypervisor: Arc<Client>,
        host_id: HostId,
        runners: Option<crate::runners::InstanceSync>,
    ) -> Result<Arc<Manager>> {
        let images = self.image_store(host_id);
        let capacity = host_capacity(&self.cfg)?;
        tracing::info!(
            memory_mib = %capacity.memory_mib,
            disk_gib = %capacity.disk_gib,
            overcommit_ratio = self.cfg.overcommit_ratio,
            "host capacity: the ceiling on create and resize"
        );
        let store = Arc::new(LifecycleStore(
            self.store.clone(),
            crate::adapters::LocalCapacity {
                host_id,
                capacity,
                overcommit_ratio: self.cfg.overcommit_ratio,
            },
        ));
        let fleet = Arc::new(crate::adapters::RunnerFleet {
            store: self.store.clone(),
            images,
            seeds: Arc::new(bento_cloudinit::Builder::default()),
            hypervisor: hypervisor.clone(),
            storage_dir: PathBuf::from(&self.cfg.storage_dir),
            host_id,
            runners,
        });
        Ok(Arc::new(Manager::new(bento_lifecycle::Config {
            definer: Some(hypervisor.clone()),
            autostart_clearer: Some(hypervisor.clone()),
            host_id,
            name_cooldown: self.cfg.cooldown(),
            max_vcpu: self.cfg.max_vcpu,
            batch_size: usize::try_from(self.cfg.restore_batch_size)?,
            dns: self.cfg.dns.clone(),
            ..bento_lifecycle::Config::new(
                hypervisor.clone(),
                store,
                fleet,
                Arc::new(bento_cloudinit::Builder::default()),
                self.plan,
                PathBuf::from(&self.cfg.storage_dir),
            )
        })?))
    }
}

/// Runs the host requirements before a service opens a listener.
/// An unmet fatal requirement stops startup; the rest warn.
pub(crate) async fn host_checks(app: &App) -> Result<()> {
    let nested_wanted = app
        .store
        .instances()
        .await
        .unwrap_or_default()
        .iter()
        .any(|instance| instance.nested);
    let report = bento_preflight::host_requirements(
        &app.cfg,
        nested_wanted,
        bento_preflight::Privilege::Actual,
        &bento_preflight::HostProbe,
    );
    for warning in report
        .requirements
        .iter()
        .filter(|requirement| requirement.status == bento_preflight::Status::Warn)
    {
        tracing::warn!(check = %warning.title, detail = %warning.detail, "host check");
    }
    if !report.ok() {
        let failures = report
            .unmet()
            .iter()
            .filter(|requirement| requirement.fatal)
            .map(|requirement| format!("{}: {}", requirement.title, requirement.detail))
            .collect::<Vec<_>>()
            .join("\n  ");
        bail!("host requirements not met:\n  {failures}");
    }
    Ok(())
}

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;

/// The ceiling a create or resize is checked against: host memory
/// times the overcommit ratio, and the size of the volume that
/// holds the overlays, against virtual disk size. Read once; a failure stops
/// startup rather than leaving the host unbounded.
fn host_capacity(cfg: &Config) -> Result<Capacity> {
    let memory = bento_hostinfo::read_memory().context("read /proc/meminfo")?;
    if memory.total == 0 {
        bail!("/proc/meminfo carries no MemTotal, so the host memory ceiling is unknown");
    }
    let storage = bento_hostinfo::disk_usage(Path::new(&cfg.storage_dir))
        .with_context(|| format!("read the storage volume at {}", cfg.storage_dir))?;
    Ok(capacity_from(
        memory.total,
        storage.total,
        cfg.overcommit_ratio,
    ))
}

/// The arithmetic of [`host_capacity`], apart from the host it reads.
fn capacity_from(memory_bytes: u64, storage_bytes: u64, overcommit_ratio: f64) -> Capacity {
    Capacity::from_host(memory_bytes / MIB, storage_bytes / GIB, overcommit_ratio)
}

/// The URL the proxy dials for the control plane; a wildcard host becomes
/// loopback.
pub(crate) fn control_url(listen: &str) -> Result<String> {
    let address = bento_config::resolve_listen_addr(listen)?;
    let host = if address.ip().is_unspecified() {
        "127.0.0.1".to_owned()
    } else {
        address.ip().to_string()
    };
    Ok(format!(
        "http://{}",
        SocketAddr::new(host.parse()?, address.port())
    ))
}

/// The host half of a listen address for the proxy's port fan-out; `None`
/// means every interface.
pub(crate) fn bind_host(listen: &str) -> Result<Option<std::net::IpAddr>> {
    let address = bento_config::resolve_listen_addr(listen)?;
    Ok((!address.ip().is_unspecified()).then(|| address.ip()))
}

/// The proxy's main port: where the TLS terminator in front of Bento
/// forwards.
pub(crate) fn main_port(listen: &str) -> Result<u16> {
    Ok(bento_config::resolve_listen_addr(listen)?.port())
}

pub(crate) async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut interrupt = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listen_addresses_become_urls_hosts_and_ports() {
        assert_eq!(
            control_url("127.0.0.1:8080").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(control_url(":8080").unwrap(), "http://127.0.0.1:8080");
        assert_eq!(bind_host(":443").unwrap(), None);
        assert_eq!(
            bind_host("192.0.2.1:443").unwrap(),
            Some("192.0.2.1".parse().unwrap())
        );
        assert_eq!(main_port(":443").unwrap(), 443);
        assert!(main_port("nonsense").is_err());
    }

    #[test]
    fn capacity_applies_the_overcommit_ratio_to_memory_only() {
        let memory = 64 * 1024 * MIB; // 64 GiB
        let storage = 900 * GIB;

        // Ratio 1.0 is the host as it is.
        assert_eq!(
            capacity_from(memory, storage, 1.0),
            Capacity::limited(65_536, 900)
        );

        // A higher ratio raises memory only; a full volume stops every guest.
        assert_eq!(
            capacity_from(memory, storage, 1.5),
            Capacity::limited(98_304, 900)
        );
    }

    #[test]
    fn capacity_rounds_down_rather_than_promising_room() {
        // Under one GiB the limit is zero, which refuses every disk; it never
        // reads as unbounded.
        let capacity = capacity_from(MIB * 3 / 2, GIB / 2, 1.0);
        assert_eq!(capacity, Capacity::limited(1, 0));
    }
}
