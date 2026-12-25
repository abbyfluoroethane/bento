//! The lifecycle backends behind the command line and the HTTP API.

use std::{io, sync::Arc};

use async_trait::async_trait;
use bento_api::{BackendError as ApiError, StatusError as ApiStatusError};
use bento_cli::{BackendError as CliError, ReadWrite};
use bento_hypervisor::StopResult;
use bento_lifecycle::{Apply, Manager, NewRequest, ResizeRequest, ResizeResult};
use bento_store::{Error as StoreError, Store};
use bento_types::{HardwareState, HostId, Instance, InstanceId, User, UserId, Visibility};
use http::StatusCode;

use super::api_store::{api_store_error, backend_error};
use crate::firewall::Firewall;

/// What the command line and the HTTP API share: the lifecycle manager and
/// the firewall that follows each change.
#[derive(Clone)]
pub(crate) struct Backend {
    pub(crate) manager: Arc<Manager>,
    pub(crate) store: Store,
    pub(crate) host_id: HostId,
    /// The public key that lets the SSH frontend reach every guest.
    pub(crate) frontend_key: Option<String>,
    pub(crate) firewall: Option<Arc<Firewall>>,
}

/// A change committed but the firewall did not follow it.
#[derive(Debug, thiserror::Error)]
#[error("{change}, but the firewall reload failed: {source:#}")]
pub(crate) struct FirewallReloadFailed {
    change: &'static str,
    source: anyhow::Error,
}

impl From<FirewallReloadFailed> for ApiError {
    fn from(error: FirewallReloadFailed) -> Self {
        Self::other(error)
    }
}

impl From<FirewallReloadFailed> for CliError {
    fn from(error: FirewallReloadFailed) -> Self {
        Self::other(error)
    }
}

impl Backend {
    /// Restarts an instance. This and [`Self::resize`] can stop it and start
    /// it again, so they run to their end even when the browser or the SSH
    /// client that asked is gone: a dropped request must not leave the
    /// instance off.
    async fn restart(&self, uuid: InstanceId) -> bento_lifecycle::Result<()> {
        let manager = Arc::clone(&self.manager);
        detached(async move { manager.restart(uuid).await }).await
    }

    async fn resize(&self, request: ResizeRequest) -> bento_lifecycle::Result<ResizeResult> {
        let manager = Arc::clone(&self.manager);
        detached(async move { manager.resize(request).await }).await
    }

    /// Copies an instance, then reloads the firewall. A disk copy can take
    /// minutes, so both run to their end when the client that asked is gone:
    /// a dropped request would leave a row that never ends `provisioning`.
    async fn copy(
        &self,
        source: InstanceId,
        request: NewRequest,
    ) -> bento_lifecycle::Result<(Instance, Result<(), FirewallReloadFailed>)> {
        let backend = self.clone();
        detached(async move {
            let instance = backend.manager.copy(source, request).await?;
            let reloaded = backend.reload_firewall_after("instance copied").await;
            Ok((instance, reloaded))
        })
        .await
    }

    /// Reloads the firewall after `change` was committed.
    async fn reload_firewall_after(
        &self,
        change: &'static str,
    ) -> Result<(), FirewallReloadFailed> {
        let Some(firewall) = &self.firewall else {
            return Ok(());
        };
        firewall
            .reload()
            .await
            .map_err(|source| FirewallReloadFailed { change, source })
    }

    async fn new_request(
        &self,
        owner_id: UserId,
        spec: bento_api::CreateSpec,
    ) -> Result<NewRequest, StoreError> {
        let bento_api::CreateSpec {
            name,
            image,
            arch,
            vcpu,
            memory_mib,
            disk_gib,
            nested,
            ksm,
        } = spec;
        let owner = self.store.user_by_id(owner_id).await?;
        let keys = self.store.ssh_keys_for_user(owner_id).await?;
        let mut ssh_keys = keys
            .into_iter()
            .map(|key| key.public_key)
            .collect::<Vec<_>>();
        ssh_keys.extend(self.frontend_key.clone());
        Ok(NewRequest {
            name,
            owner,
            host_id: self.host_id,
            ssh_keys,
            image_name: image,
            arch,
            vcpu,
            memory_mib,
            disk_gib,
            nested,
            disable_ksm: !ksm,
            http_port: 0,
        })
    }
}

/// Runs `work` in its own task and waits for it. Dropping the wait leaves the
/// work running.
async fn detached<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> T {
    match tokio::spawn(work).await {
        Ok(value) => value,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

fn apply(restart: bool) -> Apply {
    if restart {
        Apply::Now
    } else {
        Apply::AtRestart
    }
}

/// The command line's create request in the API's terms.
fn create_spec(request: bento_cli::CreateRequest) -> (UserId, bento_api::CreateSpec) {
    (
        request.owner_id,
        bento_api::CreateSpec {
            name: request.name,
            image: request.image,
            arch: request.arch,
            vcpu: request.vcpu,
            memory_mib: request.memory_mib,
            disk_gib: request.disk_gib,
            nested: request.nested,
            ksm: request.ksm,
        },
    )
}

/// The backend behind the command line.
pub(crate) struct CliBackend(pub(crate) Backend);

#[async_trait]
impl bento_cli::Lifecycle for CliBackend {
    async fn create(&self, request: bento_cli::CreateRequest) -> Result<Instance, CliError> {
        let (owner_id, spec) = create_spec(request);
        let request = self.0.new_request(owner_id, spec).await?;
        let instance = self
            .0
            .manager
            .create(request)
            .await
            .map_err(CliError::other)?;
        self.0.reload_firewall_after("instance created").await?;
        Ok(instance)
    }

    async fn start(&self, instance: Instance) -> Result<(), CliError> {
        self.0
            .manager
            .start(instance.uuid)
            .await
            .map_err(CliError::other)
    }

    async fn stop(&self, instance: Instance) -> Result<StopResult, CliError> {
        self.0
            .manager
            .stop(instance.uuid)
            .await
            .map_err(CliError::other)
    }

    async fn restart(&self, instance: Instance) -> Result<(), CliError> {
        self.0.restart(instance.uuid).await.map_err(CliError::other)
    }

    async fn remove(&self, instance: Instance) -> Result<(), CliError> {
        self.0
            .manager
            .remove(instance.uuid)
            .await
            .map_err(CliError::other)?;
        self.0.reload_firewall_after("instance removed").await?;
        Ok(())
    }

    async fn rename(&self, instance: Instance, new_name: &str) -> Result<(), CliError> {
        self.0
            .manager
            .rename(instance.uuid, new_name)
            .await
            .map_err(CliError::other)
    }

    async fn copy(
        &self,
        source: Instance,
        request: bento_cli::CreateRequest,
    ) -> Result<Instance, CliError> {
        let (owner_id, spec) = create_spec(request);
        let request = self.0.new_request(owner_id, spec).await?;
        let (instance, reloaded) = self
            .0
            .copy(source.uuid, request)
            .await
            .map_err(CliError::other)?;
        reloaded?;
        Ok(instance)
    }

    async fn resize(
        &self,
        instance: Instance,
        request: bento_cli::ResizeRequest,
    ) -> Result<HardwareState, CliError> {
        let result = self
            .0
            .resize(ResizeRequest {
                uuid: instance.uuid,
                vcpu: request.vcpu.unwrap_or(instance.vcpu),
                memory_mib: request.memory_mib.unwrap_or(instance.memory_mib),
                disk_gib: request.disk_gib.unwrap_or(instance.disk_gib),
                nested: request.nested.unwrap_or(instance.nested),
                apply: apply(request.restart),
            })
            .await
            .map_err(CliError::other)?;
        Ok(result.hardware)
    }

    async fn console(&self, _instance: Instance, _rw: &mut dyn ReadWrite) -> Result<(), CliError> {
        // The serial console is future work.
        Err(CliError::other(io::Error::other(
            "the serial console is not available; connect with ssh instead",
        )))
    }

    async fn set_http_port(&self, instance: Instance, port: u16) -> Result<(), CliError> {
        self.0.store.set_http_port(instance.uuid, port).await?;
        self.0.reload_firewall_after("port stored").await?;
        Ok(())
    }

    async fn set_visibility(
        &self,
        instance: Instance,
        visibility: Visibility,
    ) -> Result<(), CliError> {
        self.0
            .store
            .set_visibility(instance.uuid, visibility)
            .await?;
        self.0.reload_firewall_after("visibility stored").await?;
        Ok(())
    }
}

/// The backend behind the HTTP API.
pub(crate) struct ApiBackend(pub(crate) Backend);

/// Translates a lifecycle failure into the API's vocabulary. The lifecycle
/// seam boxes the store's and the machine adapters' errors, so this walks the
/// source chain for them: without it a capacity refusal, a taken name, or a
/// missing row would reach the client as 500 instead of 409 or 404.
pub(crate) fn api_lifecycle_error(error: bento_lifecycle::Error) -> ApiError {
    use bento_lifecycle::Error as E;
    // A request that conflicts with the instance or the host is 409; a disk
    // shrink is a bad value.
    let status = match &error {
        E::RenameNeedsStop { .. }
        | E::CopySourceRunning { .. }
        | E::DiskInUse(_)
        | E::NestedUnavailable(_)
        | E::StillProvisioning(_)
        | E::ImageRetired(_)
        | E::NoImageOnHost { .. } => Some(StatusCode::CONFLICT),
        E::DiskShrink { .. } | E::DiskTooSmall { .. } | E::TooManyVcpu { .. } | E::Invalid(_) => {
            Some(StatusCode::BAD_REQUEST)
        }
        _ => None,
    };
    if let Some(status) = status {
        return ApiError::Status(ApiStatusError::new(status, error.to_string()));
    }
    let mut candidate: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(current) = candidate {
        if let Some(store_error) = current.downcast_ref::<StoreError>()
            && let Some(translated) = api_store_error(store_error)
        {
            return ApiError::Store(translated);
        }
        if let Some(status_error) = current.downcast_ref::<ApiStatusError>() {
            return ApiError::Status(ApiStatusError::new(
                status_error.http_status(),
                status_error.to_string(),
            ));
        }
        candidate = current.source();
    }
    ApiError::other(error)
}

#[async_trait]
impl bento_api::Lifecycle for ApiBackend {
    async fn copy(
        &self,
        owner: User,
        source: InstanceId,
        spec: bento_api::CreateSpec,
    ) -> Result<Instance, ApiError> {
        let request = self
            .0
            .new_request(owner.id, spec)
            .await
            .map_err(backend_error)?;
        let (instance, reloaded) = self
            .0
            .copy(source, request)
            .await
            .map_err(api_lifecycle_error)?;
        reloaded?;
        Ok(instance)
    }
    async fn create(&self, owner: User, spec: bento_api::CreateSpec) -> Result<Instance, ApiError> {
        let request = self
            .0
            .new_request(owner.id, spec)
            .await
            .map_err(backend_error)?;
        let instance = self
            .0
            .manager
            .create(request)
            .await
            .map_err(api_lifecycle_error)?;
        self.0.reload_firewall_after("instance created").await?;
        Ok(instance)
    }
    async fn delete(&self, uuid: InstanceId) -> Result<(), ApiError> {
        self.0
            .manager
            .remove(uuid)
            .await
            .map_err(api_lifecycle_error)?;
        self.0.reload_firewall_after("instance removed").await?;
        Ok(())
    }
    async fn start(&self, uuid: InstanceId) -> Result<(), ApiError> {
        self.0
            .manager
            .start(uuid)
            .await
            .map_err(api_lifecycle_error)
    }
    async fn stop(&self, uuid: InstanceId) -> Result<(), ApiError> {
        self.0
            .manager
            .stop(uuid)
            .await
            .map_err(api_lifecycle_error)?;
        Ok(())
    }
    async fn restart(&self, uuid: InstanceId) -> Result<(), ApiError> {
        self.0.restart(uuid).await.map_err(api_lifecycle_error)
    }
    async fn rename(&self, uuid: InstanceId, new_name: &str) -> Result<(), ApiError> {
        self.0
            .manager
            .rename(uuid, new_name)
            .await
            .map_err(api_lifecycle_error)
    }
    async fn resize(&self, uuid: InstanceId, spec: bento_api::ResizeSpec) -> Result<(), ApiError> {
        self.0
            .resize(ResizeRequest {
                uuid,
                vcpu: spec.vcpu,
                memory_mib: spec.memory_mib,
                disk_gib: spec.disk_gib,
                nested: spec.nested,
                apply: apply(spec.restart),
            })
            .await
            .map_err(api_lifecycle_error)?;
        Ok(())
    }
    async fn set_http_port(&self, uuid: InstanceId, port: u16) -> Result<(), ApiError> {
        self.0
            .store
            .set_http_port(uuid, port)
            .await
            .map_err(backend_error)?;
        self.0.reload_firewall_after("port stored").await?;
        Ok(())
    }
    async fn set_visibility(
        &self,
        uuid: InstanceId,
        visibility: Visibility,
    ) -> Result<(), ApiError> {
        self.0
            .store
            .set_visibility(uuid, visibility)
            .await
            .map_err(backend_error)?;
        self.0.reload_firewall_after("visibility stored").await?;
        Ok(())
    }
}
