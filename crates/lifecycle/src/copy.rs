use bento_hypervisor::Error as HypervisorError;
use bento_network::GuestNetwork;
use bento_types::{Instance, InstanceId, State};

use crate::fs::copy_file;
use crate::manager::allocate_in_owned_slot;
use crate::new::{Backing, seed};
use crate::{CopySpec, Error, Manager, NewRequest, ProvisionSpec, Result};

impl Manager {
    /// Clones a stopped instance on the machine that holds it. The clone
    /// keeps the exact backing image version and the machine, and gets its
    /// own UUID, name, network identity, and seed. Its disk may grow but
    /// never shrink. `request.host_id` is ignored: a copy never moves.
    pub async fn copy(&self, source_uuid: InstanceId, request: NewRequest) -> Result<Instance> {
        // The lock covers the stopped check and the whole file copy, so a
        // start of the source cannot tear the copy.
        let (_source_guard, source) = self.locked_instance(source_uuid).await?;
        Self::refuse_provisioning(&source)?;
        if request.name.is_empty() {
            return Err(Error::Invalid("a copy needs a target name"));
        }
        request.check_sizes("a copy needs positive vcpu, memory, and disk")?;
        self.check_vcpu(request.vcpu)?;
        if request.disk_gib < source.disk_gib {
            return Err(Error::DiskShrink {
                name: source.name,
                current_gib: source.disk_gib,
                requested_gib: request.disk_gib,
            });
        }
        let host_id = source.host_id;
        let here = host_id == self.host_id;
        // The probe reads this machine. A nested source shows that its own
        // machine can do it.
        if request.nested && (here || !source.nested) {
            self.check_nested()?;
        }
        match self
            .hyp_for(&source)
            .await?
            .state(&source.name, source.uuid)
            .await
        {
            Ok(State::Stopped) | Err(HypervisorError::DomainNotFound(_)) => {}
            Ok(state) => {
                return Err(Error::CopySourceRunning {
                    name: source.name,
                    state,
                });
            }
            Err(error) => return Err(Error::hypervisor("state", &source.name, error)),
        }
        let subnet = request.owner.subnet;
        let (address, slot) = allocate_in_owned_slot(&self.store, host_id, subnet).await?;
        let capacity = self
            .store
            .host_capacity(host_id)
            .await
            .map_err(Error::Store)?;
        let uuid = InstanceId::random();
        // The copy takes an address of its own, so it records the slot that
        // address came from, which can differ from the source's.
        let mut instance = request.provisioning_row(
            uuid,
            host_id,
            Backing {
                image_name: source.image_name.clone(),
                base_checksum: source.base_checksum.clone(),
                arch: source.arch,
            },
            address,
            slot,
        );
        // Nothing else knows this UUID yet. Holding the lock from before the
        // row exists keeps a remove from racing the rest of the copy.
        let _guard = self.lock_instance(uuid).await;
        self.store
            .create_instance(instance.clone(), self.cooldown, capacity)
            .await
            .map_err(Error::Store)?;
        if !here {
            return self.copy_elsewhere(instance, source, &request).await;
        }
        if let Err(error) =
            copy_file(&self.overlay_path(source_uuid), &self.overlay_path(uuid)).await
        {
            return Err(self.unwind_copy(&instance, Error::Io(error)).await);
        }
        if request.disk_gib > source.disk_gib
            && let Err(error) = self
                .resizer
                .resize_overlay(&self.overlay_path(uuid), request.disk_gib)
                .await
        {
            return Err(self.unwind_copy(&instance, Error::Overlay(error)).await);
        }
        let guest = match GuestNetwork::new(subnet, address, Some(&self.dns)) {
            Ok(guest) => guest,
            Err(error) => return Err(self.unwind_copy(&instance, error.into()).await),
        };
        let cloud_seed = seed(&instance, &request, &guest);
        if let Err(error) = self.iso.build(&cloud_seed, &self.seed_iso_path(uuid)).await {
            return Err(self.unwind_copy(&instance, Error::SeedIso(error)).await);
        }
        let xml = match self.domain_xml(&instance, &request.owner, true) {
            Ok(xml) => xml,
            Err(error) => return Err(self.unwind_copy(&instance, error).await),
        };
        if let Err(error) = self.hyp.create(&xml).await {
            return Err(self
                .unwind_copy(
                    &instance,
                    Error::hypervisor("create", &instance.name, error),
                )
                .await);
        }
        instance.state = self.end_provisioning(&instance, State::Running).await;
        Ok(instance)
    }

    /// Has the machine of `source` build `instance`, whose row exists. That
    /// machine holds the disk, so nothing is written here.
    async fn copy_elsewhere(
        &self,
        mut instance: Instance,
        source: Instance,
        request: &NewRequest,
    ) -> Result<Instance> {
        let guest = match GuestNetwork::new(request.owner.subnet, instance.address, Some(&self.dns))
        {
            Ok(guest) => guest,
            Err(error) => return Err(self.unwind_new(&instance, error.into(), false).await),
        };
        let network = match self.user_network_name(&request.owner) {
            Ok(name) => name,
            Err(error) => return Err(self.unwind_new(&instance, error, false).await),
        };
        let spec = CopySpec {
            provision: ProvisionSpec {
                host_id: instance.host_id,
                seed: seed(&instance, request, &guest),
                instance: instance.clone(),
                network,
                start: true,
            },
            source,
        };
        let observed = match self.fleet.copy(&spec).await {
            Ok(state) => state,
            Err(error) => return Err(self.unwind_new(&instance, Error::Fleet(error), true).await),
        };
        instance.state = self.end_provisioning(&instance, observed).await;
        tracing::info!(instance = %instance.name, source = %spec.source.name, "copied");
        Ok(instance)
    }
}
