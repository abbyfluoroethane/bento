use std::sync::Arc;

use bento_hypervisor::{Error as HypervisorError, Hypervisor, StopResult};
use bento_types::{Instance, InstanceId, State, error_chain};

use crate::state::{DesiredCause, ObservedCause};
use crate::{Error, Manager, RedefineSpec, Result};

/// The complete target shape of an instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResizeRequest {
    pub uuid: InstanceId,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub nested: bool,
}

/// What a resize changed and what the caller must explain to the user.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResizeResult {
    pub restart_required: bool,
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
    /// be missing or half built, so only a remove may act (SPEC 14.4).
    pub(crate) fn refuse_provisioning(instance: &Instance) -> Result<()> {
        if instance.state == State::Provisioning {
            return Err(Error::StillProvisioning(instance.name.clone()));
        }
        Ok(())
    }

    /// Starts a stopped instance and records desired running (SPEC 14.2).
    pub async fn start(&self, uuid: InstanceId) -> Result<()> {
        let (_guard, instance) = self.locked_instance(uuid).await?;
        Self::refuse_provisioning(&instance)?;
        let hyp = self.hyp_for(&instance).await?;
        Self::start_domain(&hyp, &instance).await?;
        self.record_desired(uuid, DesiredCause::Start).await?;
        self.record_observed(&instance, ObservedCause::StartEnded)
            .await?;
        Ok(())
    }

    /// Starts the domain for an SSH or web terminal connection. It leaves
    /// the desired state alone, so a later host reboot returns the instance
    /// to what the user last asked for (SPEC 12, 14.1).
    pub async fn start_for_connection(&self, uuid: InstanceId) -> Result<()> {
        let (_guard, instance) = self.locked_instance(uuid).await?;
        Self::refuse_provisioning(&instance)?;
        let hyp = self.hyp_for(&instance).await?;
        // The row can say `stopped` while a guest reboot or another session
        // already runs the domain, and libvirt refuses to start a running
        // domain. libvirt is authoritative (SPEC 14.1). Any other answer
        // falls through to the start, which reports it.
        if matches!(hyp.state(&instance.name).await, Ok(State::Running)) {
            return Ok(());
        }
        Self::start_domain(&hyp, &instance).await?;
        self.record_desired(uuid, DesiredCause::ConnectionStart)
            .await
    }

    async fn start_domain(hyp: &Arc<dyn Hypervisor>, instance: &Instance) -> Result<()> {
        hyp.start(&instance.name)
            .await
            .map_err(|source| Error::hypervisor("start", &instance.name, source))
    }

    /// Requests ACPI shutdown, waits, and only then destroys. Desired
    /// stopped is persisted before the wait, so a crash cannot restore the
    /// instance running (SPEC 14.2).
    pub async fn stop(&self, uuid: InstanceId) -> Result<StopResult> {
        let (_guard, instance) = self.locked_instance(uuid).await?;
        Self::refuse_provisioning(&instance)?;
        self.record_desired(uuid, DesiredCause::Stop).await?;
        let result = self
            .hyp_for(&instance)
            .await?
            .stop(&instance.name)
            .await
            .map_err(|source| Error::hypervisor("stop", &instance.name, source))?;
        self.record_observed(&instance, ObservedCause::StopEnded)
            .await?;
        tracing::info!(instance = %instance.name, ?result, "stopped");
        Ok(result)
    }

    /// Reboots and records desired running (SPEC 14.2).
    pub async fn restart(&self, uuid: InstanceId) -> Result<()> {
        let (_guard, instance) = self.locked_instance(uuid).await?;
        Self::refuse_provisioning(&instance)?;
        self.hyp_for(&instance)
            .await?
            .reboot(&instance.name)
            .await
            .map_err(|source| Error::hypervisor("restart", &instance.name, source))?;
        self.record_desired(uuid, DesiredCause::Restart).await
    }

    /// Performs the four ordered steps of `rm` (SPEC 14.2): domain, files,
    /// shares, then released name. The store combines the last two in one
    /// transaction. Nothing calls this on a timer (SPEC 2.3).
    pub async fn remove(&self, uuid: InstanceId) -> Result<()> {
        // A `provisioning` row is allowed here and a missing domain is
        // tolerated: this is how the user cleans up (SPEC 14.4). The lock
        // makes a remove wait for a create of the same instance to end.
        let (_guard, instance) = self.locked_instance(uuid).await?;
        match self.hyp_for(&instance).await?.remove(&instance.name).await {
            Ok(()) | Err(HypervisorError::DomainNotFound(_)) => {}
            Err(source) => return Err(Error::hypervisor("remove", &instance.name, source)),
        }
        // Only the machine that ran the instance can delete its files. A
        // runner does so when it undefines the domain, so this is a no-op
        // for an instance that ran elsewhere (SPEC 15.6).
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

    /// Changes vCPU, memory, disk, and nesting (SPEC 14.2). Only disk
    /// growth is supported, and host capacity is checked before any host
    /// mutation.
    pub async fn resize(&self, request: ResizeRequest) -> Result<ResizeResult> {
        let (_guard, mut instance) = self.locked_instance(request.uuid).await?;
        Self::refuse_provisioning(&instance)?;
        if request.vcpu == 0 || request.memory_mib == 0 || request.disk_gib == 0 {
            return Err(Error::Invalid(
                "resize needs positive vcpu, memory, and disk",
            ));
        }
        // An instance already above the limit keeps its count, or comes
        // down, so a lower limit never blocks a memory or disk change
        // (SPEC 8.1).
        if request.vcpu > instance.vcpu {
            self.check_vcpu(request.vcpu)?;
        }
        if request.disk_gib < instance.disk_gib {
            return Err(Error::DiskShrink {
                name: instance.name,
                current_gib: instance.disk_gib,
                requested_gib: request.disk_gib,
            });
        }
        if request.nested && !instance.nested {
            self.check_nested()?;
        }
        let result = ResizeResult {
            restart_required: request.vcpu != instance.vcpu
                || request.memory_mib != instance.memory_mib
                || request.nested != instance.nested,
            disk_grown: request.disk_gib > instance.disk_gib,
        };
        // Weighed against the ceiling of the machine that runs the
        // instance (SPEC 8.1).
        let capacity = self
            .store
            .host_capacity(instance.host_id)
            .await
            .map_err(Error::Store)?;
        // A grown disk cannot shrink again, so the capacity check runs
        // first. The row then changes only after the disk has grown: a
        // failed grow leaves the stored size as the file has it.
        self.store
            .check_resize(request.uuid, request.memory_mib, request.disk_gib, capacity)
            .await
            .map_err(Error::Store)?;
        if result.disk_grown {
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
        if result.restart_required {
            let (vcpu, memory_mib, nested) = (instance.vcpu, instance.memory_mib, instance.nested);
            instance.vcpu = request.vcpu;
            instance.memory_mib = request.memory_mib;
            instance.disk_gib = request.disk_gib;
            instance.nested = request.nested;
            if let Err(error) = self.redefine(&instance).await {
                // A row that keeps the new figures would make a retry see
                // nothing to change and skip the redefine. The file grew
                // and cannot shrink, so the row keeps the new disk size
                // (SPEC 14.3).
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
        }
        Ok(result)
    }

    /// Grows the overlay on the machine that holds it: this machine with
    /// its own resizer, any other through its runner (SPEC 15.6).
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
    /// facts that machine renders into its own XML (SPEC 15.6).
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
