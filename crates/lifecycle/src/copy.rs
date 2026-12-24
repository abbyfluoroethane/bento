use bento_hypervisor::Error as HypervisorError;
use bento_network::GuestNetwork;
use bento_types::{Instance, InstanceId, State};

use crate::fs::copy_file;
use crate::manager::allocate_in_owned_slot;
use crate::new::{Backing, seed};
use crate::{Error, Manager, NewRequest, Result};

impl Manager {
    /// Clones a stopped instance. The clone keeps the exact
    /// backing image version and the machine, and gets its own UUID, name,
    /// network identity, and seed. Its disk may grow but never shrink.
    pub async fn copy(&self, source_uuid: InstanceId, request: NewRequest) -> Result<Instance> {
        // The lock covers the stopped check and the whole file copy, so a
        // start of the source, here or from an SSH connection in `sshd`,
        // cannot tear the copy.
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
        if request.nested {
            self.check_nested()?;
        }
        // Copying an overlay is a file copy on the machine that holds it,
        // and the runner has no operation for it. A source on a runner is
        // refused, and so is a placement elsewhere. This check comes first,
        // because every later step asks this machine's libvirt and disk.
        if source.host_id != self.host_id || request.host_id != source.host_id {
            return Err(Error::CopyAcrossMachines {
                name: source.name,
                source_host: source.host_id,
                target_host: request.host_id,
            });
        }
        self.check_source_stopped(&source).await?;
        let subnet = request.owner.subnet;
        let (address, slot) = allocate_in_owned_slot(&self.store, request.host_id, subnet).await?;
        let capacity = self
            .store
            .host_capacity(request.host_id)
            .await
            .map_err(Error::Store)?;
        let uuid = InstanceId::random();
        // The copy takes an address of its own, so it records the slot that
        // address came from, which can differ from the source's.
        let mut instance = request.provisioning_row(
            uuid,
            request.host_id,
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
        let _guard = self.lock_instance(uuid).await?;
        self.store
            .create_instance(instance.clone(), self.cooldown, capacity)
            .await
            .map_err(Error::Store)?;
        if let Err(error) =
            copy_file(&self.overlay_path(source_uuid), &self.overlay_path(uuid)).await
        {
            return Err(self.unwind_copy(&instance, Error::Io(error)).await);
        }
        // The lock binds only Bento. A guest that something else started
        // meanwhile, such as `virsh`, wrote to the disk under the copy.
        if let Err(error) = self.check_source_stopped(&source).await {
            return Err(self.unwind_copy(&instance, error).await);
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

    /// Asks libvirt, not the row, whether the source of a copy is stopped.
    async fn check_source_stopped(&self, source: &Instance) -> Result<()> {
        match self.hyp.state(&source.name, source.uuid).await {
            Ok(State::Stopped) | Err(HypervisorError::DomainNotFound(_)) => Ok(()),
            Ok(state) => Err(Error::CopySourceRunning {
                name: source.name.clone(),
                state,
            }),
            Err(error) => Err(Error::hypervisor("state", &source.name, error)),
        }
    }
}
