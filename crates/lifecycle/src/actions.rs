use std::sync::Arc;

use bento_hypervisor::{Error as HypervisorError, Hypervisor, StopResult};
use bento_types::{Capacity, HardwareState, Instance, InstanceId, State, error_chain};

use crate::state::{DesiredCause, HardwareCause, ObservedCause};
use crate::{Error, Manager, RedefineSpec, Result};

/// The complete target shape of an instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResizeRequest {
    pub uuid: InstanceId,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub nested: bool,
    pub apply: Apply,
}

/// When a resize of a running instance takes effect. A stopped instance has
/// the new size at its next start either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Apply {
    /// Stop the instance, change it, and start it again. It starts again
    /// even when the change fails.
    Now,
    /// Leave it running. The new size waits for the next restart.
    AtRestart,
}

/// What a resize changed and what the caller must explain to the user.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResizeResult {
    /// Pending when the instance runs on with its old size.
    pub hardware: HardwareState,
    pub disk_grown: bool,
}

impl Manager {
    /// Writes the desired state a cause calls for.
    pub(crate) async fn record_desired(&self, uuid: InstanceId, cause: DesiredCause) -> Result<()> {
        if let Some(target) = cause.target() {
            self.store
                .set_desired_state(uuid, target)
                .await
                .map_err(Error::Store)?;
        }
        Ok(())
    }

    /// Writes the observed state a cause calls for, from the row's `state`.
    pub(crate) async fn record_observed(
        &self,
        instance: &Instance,
        cause: ObservedCause,
    ) -> Result<State> {
        let next = cause.next(Some(instance.state))?;
        self.store
            .set_observed_state(instance.uuid, next)
            .await
            .map_err(Error::Store)?;
        Ok(next)
    }

    /// An action that finds the row `provisioning` has met a create that a
    /// crash cut short, or a row that a failed create kept. The domain may
    /// be missing or half built, so only a remove may act.
    pub(crate) fn refuse_provisioning(instance: &Instance) -> Result<()> {
        if instance.state == State::Provisioning {
            return Err(Error::StillProvisioning(instance.name.clone()));
        }
        Ok(())
    }

    /// Starts a stopped instance and records desired running.
    pub async fn start(&self, uuid: InstanceId) -> Result<()> {
        let (_guard, instance) = self.locked_instance(uuid).await?;
        Self::refuse_provisioning(&instance)?;
        let hyp = self.hyp_for(&instance).await?;
        self.start_domain(&hyp, &instance).await?;
        self.record_desired(uuid, DesiredCause::Start).await?;
        self.record_observed(&instance, ObservedCause::StartEnded)
            .await?;
        Ok(())
    }

    /// Starts the domain for an SSH or web terminal connection. It leaves
    /// the desired state alone, so a later host reboot returns the instance
    /// to what the user last asked for.
    pub async fn start_for_connection(&self, uuid: InstanceId) -> Result<()> {
        let (_guard, instance) = self.locked_instance(uuid).await?;
        Self::refuse_provisioning(&instance)?;
        let hyp = self.hyp_for(&instance).await?;
        // The row can say `stopped` while a guest reboot or another session
        // already runs the domain, and libvirt refuses to start a running
        // domain. libvirt is authoritative. Any other answer
        // falls through to the start, which reports it.
        if matches!(
            hyp.state(&instance.name, instance.uuid).await,
            Ok(State::Running)
        ) {
            return Ok(());
        }
        self.start_domain(&hyp, &instance).await?;
        self.record_desired(uuid, DesiredCause::ConnectionStart)
            .await
    }

    async fn start_domain(&self, hyp: &Arc<dyn Hypervisor>, instance: &Instance) -> Result<()> {
        hyp.start(&instance.name, instance.uuid)
            .await
            .map_err(|source| Error::hypervisor("start", &instance.name, source))?;
        // The poll may not have seen the domain off since the resize.
        self.record_hardware(instance, HardwareCause::Started)
            .await?;
        Ok(())
    }

    /// Writes the hardware state a cause calls for, when it changes.
    async fn record_hardware(
        &self,
        instance: &Instance,
        cause: HardwareCause,
    ) -> Result<HardwareState> {
        let next = cause.next(instance.hardware);
        if next != instance.hardware {
            self.store
                .set_hardware_state(instance.uuid, next)
                .await
                .map_err(Error::Store)?;
        }
        Ok(next)
    }

    /// Whether the domain runs now. The row can be one poll old.
    async fn is_running(&self, instance: &Instance) -> Result<bool> {
        match self
            .hyp_for(instance)
            .await?
            .state(&instance.name, instance.uuid)
            .await
        {
            Ok(state) => Ok(state != State::Stopped),
            Err(HypervisorError::DomainNotFound(_)) => Ok(false),
            Err(source) => Err(Error::hypervisor("state", &instance.name, source)),
        }
    }

    /// Stops the domain and brings `instance` up to date. The desired state
    /// stays, so a crash before the start leaves an instance that restore
    /// starts.
    async fn power_off(&self, instance: &mut Instance) -> Result<()> {
        let result = self
            .hyp_for(instance)
            .await?
            .stop(&instance.name, instance.uuid)
            .await
            .map_err(|source| Error::hypervisor("stop", &instance.name, source))?;
        instance.state = self
            .record_observed(instance, ObservedCause::StopEnded)
            .await?;
        instance.hardware = HardwareState::Current;
        tracing::info!(instance = %instance.name, ?result, "stopped to apply its new size");
        Ok(())
    }

    async fn power_on(&self, instance: &mut Instance) -> Result<()> {
        let hyp = self.hyp_for(instance).await?;
        self.start_domain(&hyp, instance).await?;
        instance.state = self
            .record_observed(instance, ObservedCause::StartEnded)
            .await?;
        Ok(())
    }

    /// Requests ACPI shutdown, waits, and only then destroys. Desired
    /// stopped is persisted before the wait, so a crash cannot restore the
    /// instance running.
    pub async fn stop(&self, uuid: InstanceId) -> Result<StopResult> {
        let (_guard, instance) = self.locked_instance(uuid).await?;
        Self::refuse_provisioning(&instance)?;
        self.record_desired(uuid, DesiredCause::Stop).await?;
        let result = self
            .hyp_for(&instance)
            .await?
            .stop(&instance.name, instance.uuid)
            .await
            .map_err(|source| Error::hypervisor("stop", &instance.name, source))?;
        self.record_observed(&instance, ObservedCause::StopEnded)
            .await?;
        tracing::info!(instance = %instance.name, ?result, "stopped");
        Ok(result)
    }

    /// Restarts and records desired running. A reboot is enough, unless a
    /// resize waits for this restart: a reboot keeps the old hardware, so
    /// that takes a full stop and start.
    pub async fn restart(&self, uuid: InstanceId) -> Result<()> {
        let (_guard, mut instance) = self.locked_instance(uuid).await?;
        Self::refuse_provisioning(&instance)?;
        if instance.hardware == HardwareState::RestartPending {
            self.record_desired(uuid, DesiredCause::Restart).await?;
            self.power_off(&mut instance).await?;
            return self.power_on(&mut instance).await;
        }
        self.hyp_for(&instance)
            .await?
            .reboot(&instance.name, instance.uuid)
            .await
            .map_err(|source| Error::hypervisor("restart", &instance.name, source))?;
        self.record_desired(uuid, DesiredCause::Restart).await
    }

    /// Performs the four ordered steps of `rm`: domain, files,
    /// shares, then released name. The store combines the last two in one
    /// transaction. Nothing calls this on a timer.
    pub async fn remove(&self, uuid: InstanceId) -> Result<()> {
        // A `provisioning` row is allowed here and a missing domain is
        // tolerated: this is how the user cleans up. The lock
        // makes a remove wait for a create of the same instance to end.
        let (_guard, instance) = self.locked_instance(uuid).await?;
        let hyp = self.hyp_for(&instance).await?;
        // A domain that only shares the name reads as missing here, so a
        // row whose own domain is gone never takes another guest with it.
        match hyp.remove(&instance.name, instance.uuid).await {
            Ok(()) | Err(HypervisorError::DomainNotFound(_)) => {}
            Err(source) => return Err(Error::hypervisor("remove", &instance.name, source)),
        }
        // Only the machine that ran the instance can delete its files. A
        // runner does so when it undefines the domain, so this is a no-op
        // for an instance that ran elsewhere.
        if let Err(error) = self.fleet.deprovision(instance.host_id, &instance).await {
            tracing::warn!(
                instance = %instance.name,
                error = %error_chain(&*error),
                "files not deleted"
            );
        }
        self.store
            .delete_instance(uuid)
            .await
            .map_err(Error::Store)?;
        self.forget(uuid);
        tracing::info!(instance = %instance.name, "removed");
        Ok(())
    }

    /// Changes vCPU, memory, disk, and nesting. Only disk growth is
    /// supported. Every check runs before anything stops or changes.
    pub async fn resize(&self, request: ResizeRequest) -> Result<ResizeResult> {
        let (_guard, mut instance) = self.locked_instance(request.uuid).await?;
        Self::refuse_provisioning(&instance)?;
        let capacity = self.check_resize(&request, &instance).await?;
        let running = self.is_running(&instance).await?;
        if !running || request.apply == Apply::AtRestart {
            if running && request.disk_gib > instance.disk_gib {
                return Err(Error::DiskInUse(instance.name));
            }
            return self
                .apply_resize(&request, instance, running, capacity)
                .await;
        }
        self.power_off(&mut instance).await?;
        let result = self
            .apply_resize(&request, instance.clone(), false, capacity)
            .await;
        // A refused change must not leave the instance off.
        let started = self.power_on(&mut instance).await;
        let result = result?;
        started?;
        Ok(result)
    }

    /// Refuses a resize that cannot work, and returns the ceiling of the
    /// machine that runs the instance.
    async fn check_resize(&self, request: &ResizeRequest, instance: &Instance) -> Result<Capacity> {
        if request.vcpu == 0 || request.memory_mib == 0 || request.disk_gib == 0 {
            return Err(Error::Invalid(
                "resize needs positive vcpu, memory, and disk",
            ));
        }
        // An instance already above the limit keeps its count, or comes
        // down, so a lower limit never blocks a memory or disk change.
        if request.vcpu > instance.vcpu {
            self.check_vcpu(request.vcpu)?;
        }
        if request.disk_gib < instance.disk_gib {
            return Err(Error::DiskShrink {
                name: instance.name.clone(),
                current_gib: instance.disk_gib,
                requested_gib: request.disk_gib,
            });
        }
        if request.nested && !instance.nested {
            self.check_nested()?;
        }
        let capacity = self
            .store
            .host_capacity(instance.host_id)
            .await
            .map_err(Error::Store)?;
        self.store
            .check_resize(request.uuid, request.memory_mib, request.disk_gib, capacity)
            .await
            .map_err(Error::Store)?;
        Ok(capacity)
    }

    /// Makes the changes of a checked resize. A grown disk cannot shrink
    /// again, so the row changes only after the file has grown: a failed
    /// grow leaves the stored size as the file has it.
    async fn apply_resize(
        &self,
        request: &ResizeRequest,
        mut instance: Instance,
        running: bool,
        capacity: Capacity,
    ) -> Result<ResizeResult> {
        let disk_grown = request.disk_gib > instance.disk_gib;
        let redefine = request.vcpu != instance.vcpu
            || request.memory_mib != instance.memory_mib
            || request.nested != instance.nested;
        if disk_grown {
            self.grow_disk(&instance, request.disk_gib).await?;
        }
        self.store
            .resize(
                request.uuid,
                request.vcpu,
                request.memory_mib,
                request.disk_gib,
                request.nested,
                capacity,
            )
            .await
            .map_err(Error::Store)?;
        if !redefine {
            return Ok(ResizeResult {
                hardware: instance.hardware,
                disk_grown,
            });
        }
        let (vcpu, memory_mib, nested) = (instance.vcpu, instance.memory_mib, instance.nested);
        instance.vcpu = request.vcpu;
        instance.memory_mib = request.memory_mib;
        instance.disk_gib = request.disk_gib;
        instance.nested = request.nested;
        if let Err(error) = self.redefine(&instance).await {
            // A row that keeps the new figures would make a retry see
            // nothing to change and skip the redefine. The file grew and
            // cannot shrink, so the row keeps the new disk size.
            if let Err(revert) = self
                .store
                .resize(
                    request.uuid,
                    vcpu,
                    memory_mib,
                    request.disk_gib,
                    nested,
                    capacity,
                )
                .await
            {
                tracing::error!(
                    instance = %instance.name,
                    error = %error_chain(&*revert),
                    "row not reverted after a failed redefine"
                );
            }
            return Err(error);
        }
        let hardware = self
            .record_hardware(&instance, HardwareCause::Redefined { running })
            .await?;
        Ok(ResizeResult {
            hardware,
            disk_grown,
        })
    }

    /// Grows the overlay on the machine that holds it: this machine with
    /// its own resizer, any other through its runner.
    async fn grow_disk(&self, instance: &Instance, disk_gib: u64) -> Result<()> {
        if instance.host_id == self.host_id {
            return self
                .resizer
                .resize_overlay(&self.overlay_path(instance.uuid), disk_gib)
                .await
                .map_err(Error::Overlay);
        }
        self.fleet
            .resize_disk(instance.host_id, instance, disk_gib)
            .await
            .map_err(Error::Fleet)
    }

    pub(crate) async fn redefine(&self, instance: &Instance) -> Result<()> {
        if instance.host_id != self.host_id {
            // The local definer would put the domain on this machine.
            self.redefine_elsewhere(instance, None).await?;
            return Ok(());
        }
        let Some(definer) = &self.definer else {
            tracing::warn!(
                instance = %instance.name,
                "hypervisor cannot redefine XML; the stored configuration applies at the next redefine"
            );
            return Ok(());
        };
        let with_iso = self.seed_iso_path(instance.uuid).exists();
        let xml = self.domain_xml_for(instance, with_iso).await?;
        definer
            .define(&xml)
            .await
            .map_err(|source| Error::hypervisor("redefine", &instance.name, source))
    }

    /// Asks the machine that runs `instance` to define it again, with the
    /// facts that machine renders into its own XML.
    /// `previous_name` is the domain name libvirt has now, for a rename.
    pub(crate) async fn redefine_elsewhere(
        &self,
        instance: &Instance,
        previous_name: Option<&str>,
    ) -> Result<State> {
        let owner = self
            .store
            .user_by_id(instance.owner_id)
            .await
            .map_err(Error::Store)?;
        let spec = RedefineSpec {
            host_id: instance.host_id,
            instance: instance.clone(),
            network: self.user_network_name(&owner)?,
            previous_name: previous_name.map(str::to_owned),
        };
        self.fleet.redefine(&spec).await.map_err(Error::Fleet)
    }
}
