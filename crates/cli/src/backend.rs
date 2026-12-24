use std::error::Error as StdError;
use std::io::{Read, Write};

use async_trait::async_trait;
use bento_hypervisor::StopResult;
use bento_store::Error as StoreError;
use bento_types::{
    Access, Arch, HardwareState, ImageStatus, Instance, InstanceId, Share, SshKey, User, UserId,
    Visibility,
};

/// Why a call across a CLI integration seam failed. The command line words a
/// store refusal itself; everything else prints as its cause chain.
#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Other(Box<dyn StdError + Send + Sync + 'static>),
}

impl BackendError {
    /// Wraps a failure the command line has no wording for.
    pub fn other(error: impl Into<Box<dyn StdError + Send + Sync + 'static>>) -> Self {
        Self::Other(error.into())
    }
}

/// A combined session stream used by interactive commands such as console.
pub trait ReadWrite: Read + Write + Send {}

impl<T: Read + Write + Send> ReadWrite for T {}

/// The slice of the data layer used by the CLI. The data store satisfies it;
/// tests use a fake.
#[async_trait]
pub trait Store: Send + Sync {
    async fn user_by_id(&self, id: UserId) -> Result<User, BackendError>;
    async fn user_by_name(&self, name: &str) -> Result<User, BackendError>;
    async fn instance_by_name(&self, name: &str) -> Result<Instance, BackendError>;
    async fn instances_by_owner(&self, owner_id: UserId) -> Result<Vec<Instance>, BackendError>;
    async fn instances_shared_with(&self, user_id: UserId) -> Result<Vec<Instance>, BackendError>;
    async fn instances(&self) -> Result<Vec<Instance>, BackendError>;
    async fn has_access(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<bool, BackendError>;
    /// The level shares give the user on the instance, ignoring ownership.
    async fn access_for(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<Option<Access>, BackendError>;
    async fn add_share(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
        level: Access,
    ) -> Result<(), BackendError>;
    async fn set_everyone_share(
        &self,
        instance_uuid: InstanceId,
        level: Option<Access>,
    ) -> Result<(), BackendError>;
    async fn everyone_share(
        &self,
        instance_uuid: InstanceId,
    ) -> Result<Option<Access>, BackendError>;
    async fn remove_share(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<(), BackendError>;
    async fn shares_for(&self, instance_uuid: InstanceId) -> Result<Vec<Share>, BackendError>;
    async fn add_ssh_key(
        &self,
        user_id: UserId,
        public_key: &str,
        fingerprint: &str,
        comment: &str,
    ) -> Result<i64, BackendError>;
    async fn ssh_keys_for_user(&self, user_id: UserId) -> Result<Vec<SshKey>, BackendError>;
    async fn delete_ssh_key(&self, user_id: UserId, key_id: i64) -> Result<(), BackendError>;
    async fn image_status(&self) -> Result<Vec<ImageStatus>, BackendError>;
}

#[async_trait]
impl Store for bento_store::Store {
    async fn user_by_id(&self, id: UserId) -> Result<User, BackendError> {
        Ok(self.user_by_id(id).await?)
    }
    async fn user_by_name(&self, name: &str) -> Result<User, BackendError> {
        Ok(self.user_by_name(name).await?)
    }
    async fn instance_by_name(&self, name: &str) -> Result<Instance, BackendError> {
        Ok(self.instance_by_name(name).await?)
    }
    async fn instances_by_owner(&self, owner_id: UserId) -> Result<Vec<Instance>, BackendError> {
        Ok(self.instances_by_owner(owner_id).await?)
    }
    async fn instances_shared_with(&self, user_id: UserId) -> Result<Vec<Instance>, BackendError> {
        Ok(self.instances_shared_with(user_id).await?)
    }
    async fn instances(&self) -> Result<Vec<Instance>, BackendError> {
        Ok(self.instances().await?)
    }
    async fn has_access(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<bool, BackendError> {
        Ok(self.has_access(instance_uuid, user_id).await?)
    }
    async fn access_for(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<Option<Access>, BackendError> {
        Ok(self.access_for(instance_uuid, user_id).await?)
    }
    async fn add_share(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
        level: Access,
    ) -> Result<(), BackendError> {
        Ok(self.add_share(instance_uuid, user_id, level).await?)
    }
    async fn set_everyone_share(
        &self,
        instance_uuid: InstanceId,
        level: Option<Access>,
    ) -> Result<(), BackendError> {
        Ok(self.set_everyone_share(instance_uuid, level).await?)
    }
    async fn everyone_share(
        &self,
        instance_uuid: InstanceId,
    ) -> Result<Option<Access>, BackendError> {
        Ok(self.everyone_share(instance_uuid).await?)
    }
    async fn remove_share(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<(), BackendError> {
        Ok(self.remove_share(instance_uuid, user_id).await?)
    }
    async fn shares_for(&self, instance_uuid: InstanceId) -> Result<Vec<Share>, BackendError> {
        Ok(self.shares_for(instance_uuid).await?)
    }
    async fn add_ssh_key(
        &self,
        user_id: UserId,
        public_key: &str,
        fingerprint: &str,
        comment: &str,
    ) -> Result<i64, BackendError> {
        Ok(self
            .add_ssh_key(user_id, public_key, fingerprint, comment)
            .await?)
    }
    async fn ssh_keys_for_user(&self, user_id: UserId) -> Result<Vec<SshKey>, BackendError> {
        Ok(self.ssh_keys_for_user(user_id).await?)
    }
    async fn delete_ssh_key(&self, user_id: UserId, key_id: i64) -> Result<(), BackendError> {
        Ok(self.delete_ssh_key(user_id, key_id).await?)
    }
    async fn image_status(&self) -> Result<Vec<ImageStatus>, BackendError> {
        Ok(self.image_status().await?)
    }
}

/// Describes a `new` or the target of a `cp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateRequest {
    pub owner_id: UserId,
    pub name: String,
    pub image: String,
    pub arch: Option<Arch>,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub nested: bool,
    pub ksm: bool,
}

/// Carries the changed values of a `resize`; `None` means unchanged (SPEC
/// 14.2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResizeRequest {
    pub vcpu: Option<u32>,
    pub memory_mib: Option<u64>,
    pub disk_gib: Option<u64>,
    pub nested: Option<bool>,
    /// Stops a running instance for the change and starts it again.
    pub restart: bool,
}

/// The consumer-side view of the instance lifecycle actions (SPEC 14).
/// Implementations own the capacity check, the name cooldown, desired-state
/// bookkeeping, and hypervisor calls.
#[async_trait]
pub trait Lifecycle: Send + Sync {
    /// Builds and starts a new instance (`new`).
    async fn create(&self, request: CreateRequest) -> Result<Instance, BackendError>;
    /// Starts a stopped instance and sets desired state running.
    async fn start(&self, instance: Instance) -> Result<(), BackendError>;
    /// Stops the instance (ACPI request, 60 s wait, then destroy) and reports
    /// which path the stop took.
    async fn stop(&self, instance: Instance) -> Result<StopResult, BackendError>;
    /// Reboots the instance.
    async fn restart(&self, instance: Instance) -> Result<(), BackendError>;
    /// Runs the four `rm` steps of SPEC 14.2 in order.
    async fn remove(&self, instance: Instance) -> Result<(), BackendError>;
    /// Renames the instance; the old name enters cooldown (SPEC 10.2). No
    /// alias or redirect is created.
    async fn rename(&self, instance: Instance, new_name: &str) -> Result<(), BackendError>;
    /// Clones a stopped source into a new instance (`cp`).
    async fn copy(
        &self,
        source: Instance,
        request: CreateRequest,
    ) -> Result<Instance, BackendError>;
    /// Applies a resize; the change needs a restart.
    /// Returns whether the new size waits for a restart.
    async fn resize(
        &self,
        instance: Instance,
        request: ResizeRequest,
    ) -> Result<HardwareState, BackendError>;
    /// Attaches the serial console until the stream or console closes.
    async fn console(&self, instance: Instance, rw: &mut dyn ReadWrite)
    -> Result<(), BackendError>;
    /// Sets the default HTTP port. Published ports feed the nftables table,
    /// and SPEC 9.7 reloads the whole table on every change.
    async fn set_http_port(&self, instance: Instance, port: u16) -> Result<(), BackendError>;
    /// Sets visibility, which also changes the published ports; the same
    /// SPEC 9.7 reload applies.
    async fn set_visibility(
        &self,
        instance: Instance,
        visibility: Visibility,
    ) -> Result<(), BackendError>;
}
