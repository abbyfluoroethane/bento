//! One machine: its VMs, images, and network.
//!
//! [`Agent`] does everything Bento does to a machine. The controller calls the
//! agent of its own machine directly, and the agents of other machines through
//! [`crate::runner`]. Both take the same [`Op`], so there is one code path.
//!
//! An operation is safe to repeat. It takes facts, never paths or commands.

mod domain;
pub mod images;
pub mod libvirt;
mod network;
pub mod seed;

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use self::images::{HeldImage, Images, WantedImage};
use self::libvirt::{Ignore, Libvirt, NO_DOMAIN, OPERATION_INVALID};
use self::seed::Seed;
use crate::config::Config;
use crate::error::{Context, Result, bail, refuse};
use crate::locks::VmLocks;
use crate::net::MachineNetwork;
use crate::store::HostReport;
use crate::types::{Arch, Checksum, StopResult, VmId, lock_unpoison};

pub use domain::{Domain, escape};

/// How long a guest gets to shut down before it is turned off.
const STOP_TIMEOUT: Duration = Duration::from_secs(60);
/// How long to wait before retrying a failed image download.
const IMAGE_FAILURE_BACKOFF: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Answers [`Status`].
    Status,
    Network {
        network: MachineNetwork,
    },
    /// Fetches what is missing and deletes what nothing uses. Answers one
    /// `Result<HeldImage, String>` for each wanted image.
    Images {
        wanted: Vec<WantedImage>,
        keep: Vec<Checksum>,
    },
    /// Builds a VM and starts it. A failure leaves nothing behind.
    Create {
        domain: Domain,
        disk: Disk,
        disk_gib: u64,
        seed: Seed,
    },
    /// Changes the definition of a VM and grows its disk.
    Define {
        domain: Domain,
        disk_gib: u64,
    },
    Start {
        id: VmId,
    },
    /// Answers [`StopResult`].
    Stop {
        id: VmId,
    },
    Reboot {
        id: VmId,
    },
    /// Deletes a VM and its disk. Succeeds when there is no such VM.
    Delete {
        id: VmId,
    },
}

impl Op {
    /// The VMs that nothing else may happen to meanwhile. The source of a copy
    /// is one: a start would change its disk while it is read.
    fn vms(&self) -> Vec<VmId> {
        match self {
            Self::Create { domain, disk: Disk::CopyOf(source), .. } => vec![domain.id, *source],
            Self::Create { domain, .. } | Self::Define { domain, .. } => vec![domain.id],
            Self::Start { id } | Self::Stop { id } | Self::Reboot { id } | Self::Delete { id } => {
                vec![*id]
            }
            Self::Status | Self::Network { .. } | Self::Images { .. } => vec![],
        }
    }
}

/// What a new disk starts from.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disk {
    Image(Checksum),
    CopyOf(VmId),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    #[serde(flatten)]
    pub report: HostReport,
    /// Changes when the machine reboots.
    pub boot_id: String,
    pub usage: HostUsage,
    pub vms: Vec<VmUsage>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct HostUsage {
    /// Processor time since boot, all of it and the idle part, in ticks.
    pub cpu_total: u64,
    pub cpu_idle: u64,
    pub memory_used_mib: f64,
    pub storage_used_gib: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmUsage {
    pub id: VmId,
    pub running: bool,
    pub cpu_ns: u64,
    pub vcpus: u32,
    pub memory_used_mib: f64,
    pub storage_used_gib: f64,
}

/// Why each download failed lately, and when, keyed by `(url, pinned)`.
type ImageFailures = Mutex<HashMap<(String, Option<Checksum>), (Instant, String)>>;

pub struct Agent {
    socket: PathBuf,
    storage: PathBuf,
    images: Images,
    http: reqwest::Client,
    locks: VmLocks,
    /// Serializes image syncs so a concurrent refresh cannot sweep a newly
    /// downloaded image before the controller records it.
    image_sync: tokio::sync::Mutex<()>,
    image_failures: ImageFailures,
    /// Hash and timestamp of the last successfully applied [`MachineNetwork`].
    network_applied: Mutex<Option<(u64, Instant)>>,
}

impl Agent {
    pub fn new(config: &Config) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            socket: config.libvirt_socket(),
            storage: config.storage_dir.clone(),
            images: Images::new(&config.image_dir, &config.storage_dir)?,
            http,
            locks: VmLocks::default(),
            image_sync: tokio::sync::Mutex::new(()),
            image_failures: Mutex::default(),
            network_applied: Mutex::default(),
        })
    }

    /// Runs one operation, after those on the same VMs that came before it. A
    /// controller that gave up on a build asks for its removal, and that must
    /// not overtake the build. The wait can be long, so `admit` is asked after
    /// it. The answer is JSON, as it is over the network.
    pub async fn run(&self, op: Op, admit: impl FnOnce() -> Result<()>) -> Result<Value> {
        let mut vms = op.vms();
        // In one order, so that two operations never wait for each other.
        vms.sort_unstable_by_key(|id| id.0);
        let mut held = Vec::with_capacity(vms.len());
        for id in vms {
            held.push(self.locks.hold(id).await);
        }
        admit()?;
        let done = |()| Value::Null;
        match op {
            Op::Status => Ok(serde_json::to_value(self.status().await?)?),
            Op::Network { network } => {
                network::apply(&self.socket, &network, &self.network_applied).await.map(done)
            }
            Op::Images { wanted, keep } => {
                Ok(serde_json::to_value(self.sync_images(&wanted, keep).await)?)
            }
            Op::Create { domain, disk, disk_gib, seed } => {
                let id = domain.id;
                if self.images.disk(id).exists() {
                    bail!("VM {id} already has a disk");
                }
                let created = self.create(&domain, disk, disk_gib, &seed).await;
                if created.is_err()
                    && let Err(error) = self.delete(id).await
                {
                    tracing::warn!(%id, "cleaning up a failed create: {error:#}");
                }
                created.map(done)
            }
            Op::Define { domain, disk_gib } => {
                self.images.grow_disk(domain.id, disk_gib).await?;
                self.define(&domain).await.map(done)
            }
            // It may run already.
            Op::Start { id } => {
                self.libvirt().await?.start(id).await.ignore(OPERATION_INVALID).map(done)
            }
            Op::Stop { id } => Ok(serde_json::to_value(self.stop(id).await?)?),
            Op::Reboot { id } => self.libvirt().await?.reboot(id).await.map(done),
            Op::Delete { id } => self.delete(id).await.map(done),
        }
    }

    async fn libvirt(&self) -> Result<Libvirt> {
        Libvirt::connect(&self.socket).await
    }

    async fn status(&self) -> Result<Status> {
        let disk = rustix::fs::statvfs(&self.storage)?;
        let gib = |blocks: u64| (blocks * disk.f_frsize) as f64 / (1_u64 << 30) as f64;
        let memory = std::fs::read_to_string("/proc/meminfo")?;
        let memory = |key: &str| {
            let line = memory.lines().find_map(|line| line.strip_prefix(key)?.strip_prefix(':'));
            line.and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0)
                as f64
                / 1024.0
        };
        let cpu = std::fs::read_to_string("/proc/stat")?;
        let cpu: Vec<u64> = cpu
            .lines()
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .skip(1)
            .filter_map(|field| field.parse().ok())
            .collect();
        let used = |id| {
            let blocks = std::fs::metadata(self.images.disk(id)).map_or(0, |file| file.blocks());
            (blocks * 512) as f64 / (1_u64 << 30) as f64
        };
        let mut vms = self.libvirt().await?.stats().await?;
        for vm in &mut vms {
            vm.storage_used_gib = used(vm.id);
        }
        Ok(Status {
            report: HostReport {
                machine_id: machine_id()?,
                arch: Arch::host()?,
                cpu_count: std::thread::available_parallelism()?.get() as u64,
                memory_mib: memory("MemTotal") as u64,
                storage_gib: gib(disk.f_blocks) as u64,
                storage_free_gib: gib(disk.f_bavail) as u64,
            },
            boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim().to_owned(),
            usage: HostUsage {
                cpu_total: cpu.iter().sum(),
                cpu_idle: cpu.iter().skip(3).take(2).sum(),
                memory_used_mib: memory("MemTotal") - memory("MemAvailable"),
                storage_used_gib: gib(disk.f_blocks - disk.f_bavail),
            },
            vms,
        })
    }

    async fn sync_images(
        &self,
        wanted: &[WantedImage],
        mut keep: Vec<Checksum>,
    ) -> Vec<Result<HeldImage, String>> {
        let _sync = self.image_sync.lock().await;
        lock_unpoison(&self.image_failures)
            .retain(|_, (at, _)| at.elapsed() < IMAGE_FAILURE_BACKOFF);
        let mut held = Vec::with_capacity(wanted.len());
        for image in wanted {
            let key = (image.source.url.clone(), image.source.pinned.clone());
            let result = if let Some(found) = self.images.cached(image) {
                Ok(found)
            } else if let Some(recent) = self.recent_image_failure(&key) {
                Err(recent)
            } else {
                let fetched = self.images.ensure(&self.http, image).await;
                fetched.map_err(|error| {
                    let message = format!("{error:#}");
                    let failure = (Instant::now(), message.clone());
                    lock_unpoison(&self.image_failures).insert(key.clone(), failure);
                    message
                })
            };
            if result.is_ok() {
                lock_unpoison(&self.image_failures).remove(&key);
            }
            // A failed refresh must not lose the version it has.
            keep.extend(image.have.clone());
            keep.extend(result.iter().map(|image| image.checksum.clone()));
            held.push(result);
        }
        if let Err(error) = self.images.sweep(&keep).await {
            tracing::warn!("unused images stay: {error:#}");
        }
        held
    }

    fn recent_image_failure(&self, key: &(String, Option<Checksum>)) -> Option<String> {
        let failures = lock_unpoison(&self.image_failures);
        let (at, message) = failures.get(key)?;
        (at.elapsed() < IMAGE_FAILURE_BACKOFF)
            .then(|| format!("backing off retry after recent failure: {message}"))
    }

    async fn create(&self, domain: &Domain, disk: Disk, disk_gib: u64, seed: &Seed) -> Result<()> {
        match disk {
            Disk::Image(base) => self.images.create_disk(domain.id, &base, disk_gib).await?,
            Disk::CopyOf(source) => {
                if self.libvirt().await?.running(source).await? {
                    return Err(refuse(409, "stop the VM before copying it"));
                }
                self.images.copy_disk(domain.id, source, disk_gib).await?;
            }
        }
        std::fs::write(self.images.seed(domain.id), seed.iso())
            .context("write the cloud-init seed")?;
        self.define(domain).await?;
        self.libvirt().await?.start(domain.id).await
    }

    async fn define(&self, domain: &Domain) -> Result<()> {
        let here = Arch::host()?;
        if domain.arch != here {
            bail!("this machine is {here}, the VM is {}", domain.arch);
        }
        if domain.nested && !nested_virtualization() {
            return Err(refuse(
                409,
                "nested virtualization is off on this machine: load its KVM module with \
                 kvm_intel.nested=1 or kvm_amd.nested=1",
            ));
        }
        let mut libvirt = self.libvirt().await?;
        let name = libvirt.name_for(domain.id, &domain.title).await?;
        let seed = Some(self.images.seed(domain.id)).filter(|path| path.exists());
        let xml = domain.xml(&name, &self.images.disk(domain.id), seed.as_deref());
        libvirt.define(&xml).await
    }

    async fn stop(&self, id: VmId) -> Result<StopResult> {
        let mut libvirt = self.libvirt().await?;
        if !libvirt.running(id).await? {
            return Ok(StopResult::AlreadyStopped);
        }
        libvirt.shutdown(id).await.ignore(OPERATION_INVALID)?;
        let deadline = tokio::time::Instant::now() + STOP_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if !libvirt.running(id).await? {
                return Ok(StopResult::Graceful);
            }
        }
        libvirt.destroy(id).await.ignore(OPERATION_INVALID)?;
        Ok(StopResult::Forced)
    }

    async fn delete(&self, id: VmId) -> Result<()> {
        let mut libvirt = self.libvirt().await?;
        // It may be gone, or stopped already.
        libvirt.destroy(id).await.ignore(OPERATION_INVALID).ignore(NO_DOMAIN)?;
        libvirt.undefine(id).await.ignore(NO_DOMAIN)?;
        self.images.delete_files(id)
    }
}

/// The identity of this machine. Tests give each machine its own file.
pub fn machine_id() -> Result<String> {
    let path =
        std::env::var_os("BENTO_MACHINE_ID_FILE").unwrap_or_else(|| "/etc/machine-id".into());
    let text =
        std::fs::read_to_string(&path).with_context(|| Path::new(&path).display().to_string())?;
    match text.trim() {
        id if id.len() == 32 => Ok(id.to_owned()),
        id => bail!("{id:?} in {} is not a machine ID", Path::new(&path).display()),
    }
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_owned()
}

pub fn nested_virtualization() -> bool {
    ["kvm_intel", "kvm_amd"].iter().any(|module| {
        std::fs::read_to_string(format!("/sys/module/{module}/parameters/nested"))
            .is_ok_and(|value| matches!(value.trim(), "1" | "Y" | "y"))
    })
}

async fn command_output(program: &str, args: &[&str], input: &str) -> Result<String> {
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("run {program}"))?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    // A program that stops reading reports why on stderr.
    let _ = stdin.write_all(input.as_bytes()).await;
    drop(stdin);
    let output = child.wait_with_output().await?;
    if !output.status.success() {
        let errors = String::from_utf8_lossy(&output.stderr);
        bail!("{program} {}: {}", args.join(" "), errors.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
