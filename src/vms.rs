//! What can be done to a VM.
//!
//! Every action holds the VM's lock, asks its machine to act, and then records
//! the result. The database says what should be true; the machine is what is.

use std::sync::Arc;

use futures_util::StreamExt;
use serde::Deserialize;
use tokio::sync::OwnedMutexGuard;

use crate::config::Config;
use crate::error::{Refusal, Result, refuse};
use crate::fleet::Fleet;
use crate::locks::VmLocks;
use crate::metrics::Metrics;
use crate::net;
use crate::node::seed::Seed;
use crate::node::{Disk, Domain, Op, Status};
use crate::store::{NewVm, Policy, Store};
use crate::types::{
    Arch, Desired, Hardware, HostId, State, StopResult, User, Visibility, Vm, VmId, check_name,
};

pub struct Vms {
    pub config: Arc<Config>,
    pub store: Arc<Store>,
    pub fleet: Arc<Fleet>,
    pub metrics: Arc<Metrics>,
    /// The SSH frontend's public key. Every VM accepts it.
    pub frontend_key: String,
    pub locks: VmLocks,
}

/// What a user asks for. A field that is absent or zero takes the operator's
/// default.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub name: String,
    #[serde(default)]
    pub image: String,
    pub arch: Option<Arch>,
    #[serde(default)]
    pub vcpu: u32,
    #[serde(default)]
    pub memory_mib: u64,
    #[serde(default)]
    pub disk_gib: u64,
    #[serde(default)]
    pub nested: bool,
    pub ksm: Option<bool>,
}

/// A new size. A field that is absent or zero stays as it is.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Resize {
    pub vcpu: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub nested: Option<bool>,
    /// Stop a running VM for the change and start it again.
    pub restart: bool,
}

fn or<T: Default + PartialEq>(value: T, default: T) -> T {
    if value == T::default() { default } else { value }
}

impl Vms {
    /// Waits for the VM and reads it. A VM that is being built, or was when
    /// the controller stopped, can only be deleted.
    async fn hold(&self, id: VmId) -> Result<(OwnedMutexGuard<()>, Vm)> {
        let guard = self.locks.hold(id).await;
        let vm = self.store.vm(id)?;
        if vm.state == State::Provisioning {
            return Err(refuse(409, format!("{} did not finish provisioning; delete it", vm.name)));
        }
        Ok((guard, vm))
    }

    fn policy(&self) -> Policy {
        Policy {
            overcommit_ratio: self.config.overcommit_ratio,
            name_cooldown: self.config.name_cooldown,
        }
    }

    fn domain(&self, vm: &Vm, subnet: net::Prefix) -> Domain {
        Domain::of(vm, net::network_name(net::user_index(self.config.private_range, subnet)))
    }

    fn check_vcpu(&self, vcpu: u32) -> Result<()> {
        match self.config.max_vcpu {
            max if vcpu > max => Err(refuse(
                400,
                format!("an instance may have at most {max} vCPU, requested {vcpu}"),
            )),
            _ => Ok(()),
        }
    }

    pub async fn create(&self, owner: &User, spec: Spec) -> Result<Vm> {
        let defaults = &self.config.defaults;
        let image = or(spec.image, defaults.image.clone().unwrap_or_default());
        if image.is_empty() {
            return Err(refuse(400, "image is required: this Bento has no default image"));
        }
        self.build(NewVm {
            name: &spec.name,
            owner,
            image: &image,
            arch: spec.arch,
            vcpu: or(spec.vcpu, defaults.vcpu),
            memory_mib: or(spec.memory_mib, defaults.memory_mib),
            disk_gib: or(spec.disk_gib, defaults.disk_gib),
            nested: spec.nested,
            ksm: spec.ksm.unwrap_or(true),
            copy_of: None,
        })
        .await
    }

    /// Copies a stopped VM, disk and all, to a new VM of `owner` on the same
    /// machine.
    pub async fn copy(&self, owner: &User, source: VmId, name: &str, disk_gib: u64) -> Result<Vm> {
        let (_guard, source) = self.hold(source).await?;
        if source.state != State::Stopped {
            let message =
                format!("the copy source must be stopped: {} is {}", source.name, source.state);
            return Err(refuse(409, message));
        }
        let disk_gib = or(disk_gib, source.disk_gib);
        if disk_gib < source.disk_gib {
            return Err(refuse(400, "the disk can grow but never shrink"));
        }
        self.build(NewVm {
            name,
            owner,
            image: &source.image,
            arch: Some(source.arch),
            vcpu: source.vcpu,
            memory_mib: source.memory_mib,
            disk_gib,
            nested: source.nested,
            ksm: source.ksm,
            copy_of: Some(&source),
        })
        .await
    }

    async fn build(&self, new: NewVm<'_>) -> Result<Vm> {
        check_name(new.name, &self.config.reserved_names)?;
        self.check_vcpu(new.vcpu)?;
        let mut keys: Vec<String> =
            self.store.ssh_keys(new.owner.id)?.into_iter().map(|key| key.public_key).collect();
        keys.push(self.frontend_key.clone());

        let vm = self.store.place(&new, self.policy())?;
        let _guard = self.locks.hold(vm.uuid).await;
        let create = Op::Create {
            domain: self.domain(&vm, new.owner.subnet),
            disk: match new.copy_of {
                Some(source) => Disk::CopyOf(source.uuid),
                None => Disk::Image(vm.base_checksum.clone()),
            },
            disk_gib: vm.disk_gib,
            seed: Seed {
                instance_id: vm.uuid,
                hostname: vm.name.clone(),
                authorized_keys: keys,
                mac: vm.mac.clone(),
                address: vm.address,
                gateway: net::gateway(new.owner.subnet),
                dns: self.config.dns.clone(),
            },
        };
        let built = async {
            self.fleet.sync_network(vm.host_id).await?;
            self.fleet.call::<()>(vm.host_id, create).await
        };
        if let Err(error) = built.await {
            return Err(self.abandon(&vm, error).await);
        }
        self.store.set_state(vm.uuid, State::Running)?;
        tracing::info!(vm = %vm.name, owner = %vm.owner, machine = %vm.node, "created");
        self.store.vm(vm.uuid)
    }

    /// Undoes a failed create. The row goes only when the machine confirms
    /// that nothing is left there: its address and room must not be given
    /// away while a VM may still run.
    async fn abandon(&self, vm: &Vm, error: anyhow::Error) -> anyhow::Error {
        tracing::warn!(vm = %vm.name, machine = %vm.node, "create failed: {error:#}");
        let undo = async {
            self.fleet.call::<()>(vm.host_id, Op::Delete { id: vm.uuid }).await?;
            self.store.discard_vm(vm.uuid)
        };
        if let Err(undo) = undo.await {
            tracing::warn!(vm = %vm.name, "it stays as a stopped VM: {undo:#}");
            let _ = self.store.set_state(vm.uuid, State::Stopped);
            let _ = self.store.set_desired(vm.uuid, Desired::Stopped);
            return error.context(format!(
                "{} could not be created, and {} did not confirm that it is gone; delete it later",
                vm.name, vm.node
            ));
        }
        error
    }

    pub async fn start(&self, id: VmId) -> Result<()> {
        let (_guard, vm) = self.hold(id).await?;
        self.power_on(&vm).await?;
        // Only now: a start that failed must not happen by itself later.
        self.store.set_desired(id, Desired::Running)
    }

    /// Starts a stopped VM because someone connects to it. Its owner stopped
    /// it, so it stays stopped after the machine reboots.
    pub async fn wake(&self, id: VmId) -> Result<()> {
        let (_guard, vm) = self.hold(id).await?;
        if vm.state == State::Running { Ok(()) } else { self.power_on(&vm).await }
    }

    async fn power_on(&self, vm: &Vm) -> Result<()> {
        self.fleet.call::<()>(vm.host_id, Op::Start { id: vm.uuid }).await?;
        self.store.set_state(vm.uuid, State::Running)
    }

    async fn power_off(&self, vm: &Vm) -> Result<StopResult> {
        let result = self.fleet.call(vm.host_id, Op::Stop { id: vm.uuid }).await?;
        self.store.set_state(vm.uuid, State::Stopped)?;
        Ok(result)
    }

    pub async fn stop(&self, id: VmId) -> Result<StopResult> {
        let (_guard, vm) = self.hold(id).await?;
        self.store.set_desired(id, Desired::Stopped)?;
        self.power_off(&vm).await
    }

    pub async fn restart(&self, id: VmId) -> Result<()> {
        let (_guard, vm) = self.hold(id).await?;
        // Only a new QEMU process has a new size, and only a running guest
        // can reboot.
        if vm.state == State::Running && vm.hardware == Hardware::Current {
            self.fleet.call::<()>(vm.host_id, Op::Reboot { id }).await?;
        } else {
            self.power_off(&vm).await?;
            self.power_on(&vm).await?;
        }
        self.store.set_desired(id, Desired::Running)
    }

    pub async fn delete(&self, id: VmId) -> Result<()> {
        let _guard = self.locks.hold(id).await;
        let vm = self.store.vm(id)?;
        self.fleet.call::<()>(vm.host_id, Op::Delete { id }).await?;
        self.store.delete_vm(&vm)?;
        self.metrics.forget(id);
        tracing::info!(vm = %vm.name, owner = %vm.owner, machine = %vm.node, "deleted");
        Ok(())
    }

    /// Renames a VM. Its machine knows it by UUID, so nothing happens there.
    pub async fn rename(&self, id: VmId, name: &str) -> Result<()> {
        let (_guard, vm) = self.hold(id).await?;
        check_name(name, &self.config.reserved_names)?;
        self.store.rename_vm(&vm, name, self.config.name_cooldown)
    }

    pub async fn resize(&self, id: VmId, size: Resize) -> Result<()> {
        let (_guard, old) = self.hold(id).await?;
        let new = Vm {
            vcpu: or(size.vcpu, old.vcpu),
            memory_mib: or(size.memory_mib, old.memory_mib),
            disk_gib: or(size.disk_gib, old.disk_gib),
            nested: size.nested.unwrap_or(old.nested),
            ..old.clone()
        };
        if new.vcpu > old.vcpu {
            self.check_vcpu(new.vcpu)?;
        }
        if new.disk_gib < old.disk_gib {
            return Err(refuse(400, "the disk can grow but never shrink"));
        }
        let running = old.state != State::Stopped;
        if running && !size.restart && new.disk_gib > old.disk_gib {
            let message = "the disk can only grow while the VM is off: stop it first, or resize with a restart";
            return Err(refuse(409, message));
        }
        self.store.resize_vm(&new, self.config.overcommit_ratio)?;
        let owner = self.store.user(new.owner_id)?;
        let applied = async {
            if running && size.restart {
                self.power_off(&old).await?;
            }
            let domain = self.domain(&new, owner.subnet);
            self.fleet.call::<()>(new.host_id, Op::Define { domain, disk_gib: new.disk_gib }).await
        }
        .await;
        if applied.is_err() {
            // The old size had room before, so nothing is checked.
            self.store.resize_vm(&old, f64::INFINITY)?;
        }
        if running && size.restart {
            // It was running, so it runs again, whatever happened.
            return match (applied, self.power_on(&new).await) {
                (applied, Ok(())) => applied,
                (Ok(()), Err(down)) => Err(refuse(
                    500,
                    format!("the change was made, but the VM did not start again: {down:#}"),
                )),
                (Err(error), Err(down)) => Err(refuse(
                    error.downcast_ref::<Refusal>().map_or(500, |refusal| refusal.status),
                    format!(
                        "{error:#}. The VM may be down: it did not start again after this \
                         change: {down:#}"
                    ),
                )),
            };
        }
        applied?;
        if running {
            self.store.set_hardware(id, Hardware::RestartPending)?;
        }
        Ok(())
    }

    pub async fn set_port(&self, id: VmId, port: u16) -> Result<()> {
        let (_guard, vm) = self.hold(id).await?;
        self.store.set_port(id, port)?;
        self.fleet.sync_network(vm.host_id).await
    }

    pub async fn set_visibility(&self, id: VmId, visibility: Visibility) -> Result<()> {
        let (_guard, vm) = self.hold(id).await?;
        self.store.set_visibility(id, visibility)?;
        self.fleet.sync_network(vm.host_id).await
    }

    /// Records what a poll saw. `before` holds the rows from before the
    /// question was asked, so a VM that someone changed since is left alone.
    pub fn observe(&self, before: &[Vm], status: &Status) -> Result<()> {
        for vm in before {
            // An action in progress records its own result.
            let Some(_guard) = self.locks.try_hold(vm.uuid) else { continue };
            let seen = status.vms.iter().find(|seen| seen.id == vm.uuid);
            let running = seen.is_some_and(|seen| seen.running);
            // Nothing builds this VM, so the controller stopped during its
            // create. Without a domain there is nothing to start either.
            if vm.state == State::Provisioning
                && seen.is_none()
                && self.store.vm(vm.uuid).is_ok_and(|now| now.state == State::Provisioning)
            {
                tracing::warn!(vm = %vm.name, "its create never finished; delete it");
                self.store.set_desired(vm.uuid, Desired::Stopped)?;
            }
            self.store.observe_state(vm, if running { State::Running } else { State::Stopped })?;
        }
        Ok(())
    }

    /// Starts the VMs of a machine that should run and do not.
    pub async fn restore(self: Arc<Self>, host: HostId) {
        let vms = self.store.vms_on(host).unwrap_or_default();
        let due = vms
            .into_iter()
            .filter(|vm| vm.desired_state == Desired::Running && vm.state == State::Stopped);
        let batch = self.config.restore_batch_size;
        futures_util::stream::iter(due)
            .for_each_concurrent(batch, async |vm| {
                tracing::info!(vm = %vm.name, machine = %vm.node, "starting it again");
                if let Err(error) = self.start_again(vm.uuid).await {
                    tracing::warn!(vm = %vm.name, "did not start: {error:#}");
                }
            })
            .await;
    }

    async fn start_again(&self, id: VmId) -> Result<()> {
        let (_guard, vm) = self.hold(id).await?;
        if vm.desired_state != Desired::Running || vm.state != State::Stopped {
            return Ok(());
        }
        self.store.set_state(id, State::Starting)?;
        let started = self.power_on(&vm).await;
        if started.is_err() {
            self.store.set_state(id, State::Stopped)?;
        }
        started
    }
}
