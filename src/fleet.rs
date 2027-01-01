//! Every machine, as the controller sees it.
//!
//! One task watches each machine. Every [`POLL`] it reads the machine's
//! status, records what its VMs do, and applies the network it should have.
//! When the machine is new to this process or has rebooted, it starts the VMs
//! that should run. Images sync beside that, because a download is slow.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use crate::config::Config;
use crate::error::{Context, Refusal, Result, refuse};
use crate::locks::Locks;
use crate::metrics::Metrics;
use crate::node::images::{HeldImage, WantedImage};
use crate::node::{Agent, Disk, Op, Status, hostname, machine_id};
use crate::runner::{self, Envelope, PROTOCOL};
use crate::store::Store;
use crate::types::{Host, HostId, lock_unpoison};
use crate::vms::Vms;

pub const POLL: Duration = Duration::from_secs(30);

pub struct Fleet {
    config: Arc<Config>,
    store: Arc<Store>,
    metrics: Arc<Metrics>,
    http: reqwest::Client,
    epoch: i64,
    /// The machine this process runs on.
    local: HostId,
    agent: Agent,
    /// One network change at a time for each machine, so that an older
    /// description cannot arrive after a newer one.
    network_locks: Locks<HostId>,
    /// When the last network change of each machine began, if it succeeded.
    synced: Mutex<HashMap<HostId, Instant>>,
}

impl Fleet {
    pub fn new(
        config: Arc<Config>,
        store: Arc<Store>,
        metrics: Arc<Metrics>,
        epoch: i64,
    ) -> Result<Self> {
        let local = store.ensure_local_host(&machine_id()?, &hostname(), &config.libvirt_uri)?;
        // The entry with this machine's own runner address describes this
        // machine. It says how the others reach its VMs.
        let own = config.runner.listen.to_string();
        let (here, others): (Vec<_>, Vec<_>) =
            config.runners.iter().partition(|runner| runner.authority() == own);
        let underlay = here.first().map(|entry| entry.underlay()).transpose()?;
        let others = others
            .into_iter()
            .map(|entry| Ok((entry.name.clone(), entry.endpoint.clone(), entry.underlay()?)))
            .collect::<Result<Vec<_>>>()?;
        store.sync_runners(local, underlay, &others)?;
        store.sync_images(config.image_sources())?;
        Ok(Self {
            agent: Agent::new(&config)?,
            // A machine that is off fails fast, not after a whole timeout.
            http: reqwest::Client::builder().connect_timeout(Duration::from_secs(5)).build()?,
            network_locks: Locks::default(),
            synced: Mutex::default(),
            config,
            store,
            metrics,
            epoch,
            local,
        })
    }

    /// Runs an operation on a machine and reads its answer.
    pub async fn call<T: DeserializeOwned>(&self, host: HostId, op: Op) -> Result<T> {
        let answer = if host == self.local {
            self.agent.run(op, || Ok(())).await?
        } else {
            let host = self.store.host(host)?;
            let Some(endpoint) = &host.endpoint else {
                let message = format!("machine {} is no longer in the configuration", host.name);
                return Err(refuse(409, message));
            };
            let timeout = match op {
                Op::Status => Duration::from_secs(10),
                Op::Images { .. } => Duration::from_secs(60 * 60),
                // It reads and writes a whole disk.
                Op::Create { disk: Disk::CopyOf(_), .. } => Duration::from_secs(30 * 60),
                _ => Duration::from_secs(5 * 60),
            };
            let envelope = Envelope {
                protocol: PROTOCOL,
                machine_id: host.machine_id.clone(),
                epoch: self.epoch,
                op,
            };
            runner::call(&self.http, endpoint, &envelope, timeout)
                .await
                .map_err(|error| on_machine(error, &host))?
        };
        Ok(serde_json::from_value(answer)?)
    }

    /// Brings a machine's bridges, routes, and firewall up to date. Calls that
    /// wait while another one works share the next change.
    pub async fn sync_network(&self, host: HostId) -> Result<()> {
        let requested = Instant::now();
        let _one_at_a_time = self.network_locks.hold(host).await;
        // A change that began since this call has read what the call is for.
        if lock_unpoison(&self.synced).get(&host).is_some_and(|began| *began > requested) {
            return Ok(());
        }
        let began = Instant::now();
        lock_unpoison(&self.synced).remove(&host);
        let network = self.store.machine_network(host, self.local, &self.config)?;
        let applied = self.call::<()>(host, Op::Network { network }).await;
        let error = applied.as_ref().err().map(|error| format!("network: {error:#}"));
        self.store.record_network(host, error.as_deref())?;
        if applied.is_ok() {
            lock_unpoison(&self.synced).insert(host, began);
        }
        applied.context("apply the network")
    }

    /// Fetches the configured images onto a machine and drops unused ones.
    /// `refresh` downloads again what the machine already has, to pick up a
    /// newer build at the same URL.
    pub async fn sync_images(&self, host: HostId, refresh: bool) -> Result<()> {
        let machine = self.store.host(host)?;
        let arch = machine.arch.context("the machine has not reported its architecture")?;
        let images = self.store.wanted_images(host, arch)?;
        let mut keep = self.store.image_bases(host)?;
        keep.extend(images.iter().filter_map(|(.., have)| have.clone()));
        let wanted = images
            .iter()
            .map(|(name, source, have)| {
                // A pin that changed also needs a download.
                let current = have.clone().filter(|have| {
                    !refresh && source.pinned.as_ref().is_none_or(|pinned| pinned == have)
                });
                WantedImage { name: name.clone(), source: source.clone(), have: current }
            })
            .collect();
        let held: Vec<Result<HeldImage, String>> =
            self.call(host, Op::Images { wanted, keep }).await?;
        let mut failures = Vec::new();
        for ((name, _, had), held) in images.into_iter().zip(held) {
            match held {
                Ok(image) => {
                    if had.as_ref() != Some(&image.checksum) {
                        let checksum = &image.checksum;
                        tracing::info!(machine = %machine.name, image = %name, %checksum, "new image");
                    }
                    let HeldImage { checksum, size, virtual_size } = image;
                    self.store.record_image(host, &name, arch, &checksum, size, virtual_size)?;
                }
                Err(error) => failures.push(format!("{name}: {error}")),
            }
        }
        self.store.forget_images(host)?;
        if failures.is_empty() { Ok(()) } else { Err(anyhow::anyhow!(failures.join("; "))) }
    }

    /// The machines this controller manages.
    pub fn managed(&self) -> Result<Vec<Host>> {
        let mut hosts = self.store.hosts()?;
        hosts.retain(|host| host.id == self.local || host.endpoint.is_some());
        Ok(hosts)
    }

    /// Watches every machine until the process ends.
    pub fn watch(self: &Arc<Self>, vms: &Arc<Vms>) -> Result<()> {
        for host in self.managed()? {
            tokio::spawn(Arc::clone(self).watch_one(Arc::clone(vms), host));
        }
        Ok(())
    }

    async fn watch_one(self: Arc<Self>, vms: Arc<Vms>, host: Host) {
        let (mut id, name) = (host.id, host.name);
        let mut boot_id = String::new();
        let mut problem = String::new();
        let mut images = tokio::spawn(async {});
        let mut ticks = tokio::time::interval(POLL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let result = self.visit(&mut id, &mut boot_id, &vms).await;
            // Say what changed, not the same thing every poll.
            let now = result.err().map(|error| format!("{error:#}")).unwrap_or_default();
            if now != problem {
                match &*now {
                    "" => tracing::info!(machine = name, "machine is ready"),
                    now => tracing::warn!(machine = name, "machine has a problem: {now}"),
                }
                problem = now;
            }
            if problem.is_empty() && images.is_finished() {
                let (fleet, name) = (Arc::clone(&self), name.clone());
                images = tokio::spawn(async move {
                    if let Err(error) = fleet.sync_images(id, false).await {
                        tracing::warn!(machine = name, "images: {error:#}");
                    }
                });
            }
        }
    }

    /// One poll of one machine. `id` changes when the machine turns out to be
    /// one the database knows already.
    async fn visit(&self, id: &mut HostId, boot_id: &mut String, vms: &Arc<Vms>) -> Result<()> {
        let before = self.store.vms_on(*id)?;
        let status: Status = match self.call(*id, Op::Status).await {
            Ok(status) => status,
            Err(error) => {
                self.store.record_unreachable(*id, &format!("{error:#}"))?;
                return Err(error);
            }
        };
        *id = self.store.record_report(*id, &status.report)?;
        self.metrics.record(*id, &status.usage, &status.vms);
        vms.observe(&before, &status)?;
        self.sync_network(*id).await?;
        // Only now can its VMs attach to their networks.
        if *boot_id != status.boot_id {
            *boot_id = status.boot_id;
            tokio::spawn(Arc::clone(vms).restore(*id));
        }
        Ok(())
    }
}

/// Names the machine in an error, and keeps a refusal a refusal.
fn on_machine(error: anyhow::Error, host: &Host) -> anyhow::Error {
    match error.downcast::<Refusal>() {
        Ok(refusal) if refusal.status < 500 => refusal.into(),
        Ok(refusal) => {
            refuse(refusal.status, format!("machine {}: {}", host.name, refusal.message))
        }
        Err(error) => error.context(format!("machine {}", host.name)),
    }
}
