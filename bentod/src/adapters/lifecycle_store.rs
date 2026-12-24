//! The lifecycle manager's store: the database plus this machine's capacity.

use std::time::Duration;

use async_trait::async_trait;
use bento_lifecycle::SeamError as LifecycleError;
use bento_store::Store;
use bento_types::{
    Capacity, DesiredState, HardwareState, HostId, Image, ImageVersion, Instance, InstanceId,
    State, User, UserId,
};
use http::StatusCode;

/// This machine's own ceiling, known at startup without asking it to report
/// one (SPEC 8.1).
#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalCapacity {
    pub(crate) host_id: HostId,
    pub(crate) capacity: Capacity,
    /// A deployment setting; applies to every machine's memory.
    pub(crate) overcommit_ratio: f64,
}

/// The store behind the lifecycle manager.
pub(crate) struct LifecycleStore(pub(crate) Store, pub(crate) LocalCapacity);

#[async_trait]
impl bento_lifecycle::Store for LifecycleStore {
    async fn create_instance(
        &self,
        instance: Instance,
        cooldown: Duration,
        capacity: Capacity,
    ) -> Result<(), LifecycleError> {
        Ok(self.0.create_instance(instance, cooldown, capacity).await?)
    }
    async fn delete_instance(&self, uuid: InstanceId) -> Result<Instance, LifecycleError> {
        Ok(self.0.delete_instance(uuid).await?)
    }
    async fn instance(&self, uuid: InstanceId) -> Result<Instance, LifecycleError> {
        Ok(self.0.instance(uuid).await?)
    }
    async fn instances(&self) -> Result<Vec<Instance>, LifecycleError> {
        Ok(self.0.instances().await?)
    }
    async fn instances_on_host(&self, host_id: HostId) -> Result<Vec<Instance>, LifecycleError> {
        Ok(self.0.instances_on_host(host_id).await?)
    }
    async fn instances_to_restore(&self, host_id: HostId) -> Result<Vec<Instance>, LifecycleError> {
        Ok(self.0.instances_to_restore(host_id).await?)
    }
    async fn finish_provisioning(
        &self,
        uuid: InstanceId,
        observed: State,
    ) -> Result<bool, LifecycleError> {
        Ok(self.0.finish_provisioning(uuid, observed).await?)
    }
    async fn provisioning_instances(
        &self,
        host_id: HostId,
    ) -> Result<Vec<Instance>, LifecycleError> {
        Ok(self.0.provisioning_instances(host_id).await?)
    }
    async fn image(&self, name: &str) -> Result<Image, LifecycleError> {
        Ok(self.0.image(name).await?)
    }
    async fn host_current_version(
        &self,
        host_id: HostId,
        image_name: &str,
    ) -> Result<Option<ImageVersion>, LifecycleError> {
        Ok(self.0.host_current_version(host_id, image_name).await?)
    }
    async fn host_capacity(&self, host_id: HostId) -> Result<Capacity, LifecycleError> {
        if host_id == self.1.host_id {
            return Ok(self.1.capacity);
        }
        let seen = self.0.host_observation(host_id).await?;
        // 503 tells the client to retry once the runner reports (SPEC 8.1).
        remote_capacity(host_id, seen.as_ref(), self.1.overcommit_ratio).map_err(|error| {
            Box::new(bento_api::StatusError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                error.to_string(),
            )) as LifecycleError
        })
    }

    async fn choose_host(
        &self,
        want: bento_types::Placing,
    ) -> Result<bento_lifecycle::Placed, LifecycleError> {
        let placement = self.0.choose_host(want, self.1.overcommit_ratio).await?;
        Ok(bento_lifecycle::Placed {
            host_id: placement.host.id,
            version: placement.version,
        })
    }

    async fn placeable_hosts(&self) -> Result<usize, LifecycleError> {
        // The cheap test only; `choose_host` weighs health, slots, image and
        // room, and says why it rejected each machine (SPEC 8.2).
        Ok(self
            .0
            .hosts()
            .await?
            .into_iter()
            .filter(|host| host.enabled && host.placement == bento_types::Placement::Active)
            .count())
    }

    async fn deployment(&self) -> Result<bento_types::Deployment, LifecycleError> {
        Ok(self.0.deployment().await?)
    }

    async fn slots(&self) -> Result<Vec<bento_types::Slot>, LifecycleError> {
        Ok(self.0.slots().await?)
    }

    async fn user_by_id(&self, id: UserId) -> Result<User, LifecycleError> {
        Ok(self.0.user_by_id(id).await?)
    }
    async fn rename_instance(
        &self,
        uuid: InstanceId,
        new_name: &str,
        cooldown: Duration,
    ) -> Result<(), LifecycleError> {
        Ok(self.0.rename_instance(uuid, new_name, cooldown).await?)
    }
    async fn check_resize(
        &self,
        uuid: InstanceId,
        memory_mib: u64,
        disk_gib: u64,
        capacity: Capacity,
    ) -> Result<(), LifecycleError> {
        Ok(self
            .0
            .check_resize(uuid, memory_mib, disk_gib, capacity)
            .await?)
    }
    async fn resize(
        &self,
        uuid: InstanceId,
        vcpu: u32,
        memory_mib: u64,
        disk_gib: u64,
        nested: bool,
        capacity: Capacity,
    ) -> Result<(), LifecycleError> {
        Ok(self
            .0
            .resize(uuid, vcpu, memory_mib, disk_gib, nested, capacity)
            .await?)
    }
    async fn set_desired_state(
        &self,
        uuid: InstanceId,
        state: DesiredState,
    ) -> Result<(), LifecycleError> {
        Ok(self.0.set_desired_state(uuid, state).await?)
    }
    async fn set_observed_state(
        &self,
        uuid: InstanceId,
        state: State,
    ) -> Result<(), LifecycleError> {
        Ok(self.0.set_observed_state(uuid, state).await?)
    }
    async fn set_hardware_state(
        &self,
        uuid: InstanceId,
        hardware: HardwareState,
    ) -> Result<(), LifecycleError> {
        Ok(self.0.set_hardware_state(uuid, hardware).await?)
    }
    async fn update_observed_states(
        &self,
        states: std::collections::HashMap<InstanceId, State>,
    ) -> Result<(), LifecycleError> {
        Ok(self.0.update_observed_states(states).await?)
    }
}

/// Another machine's ceiling is what it last reported, with the deployment's
/// overcommit ratio. A missing figure never reads as unlimited (SPEC 8.1, 8.2).
fn remote_capacity(
    host_id: HostId,
    seen: Option<&bento_store::Observation>,
    overcommit_ratio: f64,
) -> Result<Capacity, CapacityUnknown> {
    let seen = seen.ok_or(CapacityUnknown::NotReported(host_id))?;
    let (Some(memory_mib), Some(disk_gib)) = (
        seen.memory_total_mib.filter(|figure| *figure > 0),
        seen.storage_total_gib.filter(|figure| *figure > 0),
    ) else {
        return Err(CapacityUnknown::NoFigures(host_id));
    };
    Ok(Capacity::from_host(memory_mib, disk_gib, overcommit_ratio))
}

#[derive(Debug, thiserror::Error)]
enum CapacityUnknown {
    #[error("machine {0} has not reported its capacity yet")]
    NotReported(HostId),
    #[error("machine {0} reported no memory or storage figure, so its capacity is unknown")]
    NoFigures(HostId),
}
