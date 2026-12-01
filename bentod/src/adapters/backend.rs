//! The lifecycle backends behind the command line and the HTTP API.

use std::{io, sync::Arc};

use async_trait::async_trait;
use bento_api::{BoxError as ApiError, StatusError as ApiStatusError};
use bento_cli::{BoxError as CliError, ReadWrite};
use bento_hypervisor::StopResult;
use bento_lifecycle::{Manager, NewRequest};
use bento_store::{Error as StoreError, Store};
use bento_types::{HostId, Instance, InstanceId, User, UserId, Visibility};
use http::StatusCode;

use super::api_store::api_store_error_ref;
use crate::firewall::Firewall;

/// What the command line and the HTTP API share: the lifecycle manager and
/// the firewall that follows each change (SPEC 9.8).
pub(crate) struct Backend {
    pub(crate) manager: Arc<Manager>,
    pub(crate) store: Store,
    pub(crate) host_id: HostId,
    pub(crate) frontend_key: String,
    pub(crate) firewall: Option<Arc<Firewall>>,
}

/// A change committed but the firewall did not follow it.
#[derive(Debug, thiserror::Error)]
#[error("{change}, but the firewall reload failed: {source:#}")]
pub(crate) struct FirewallReloadFailed {
    change: &'static str,
    source: anyhow::Error,
}

impl Backend {
    /// Reloads the firewall after `change` was committed (SPEC 9.8).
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
    ) -> anyhow::Result<NewRequest> {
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
        if !self.frontend_key.is_empty() {
            ssh_keys.push(self.frontend_key.clone());
        }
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
        let instance = self.0.manager.create(request).await?;
        self.0.reload_firewall_after("instance created").await?;
        Ok(instance)
    }

    async fn start(&self, instance: Instance) -> Result<(), CliError> {
        Ok(self.0.manager.start(instance.uuid).await?)
    }

    async fn stop(&self, instance: Instance) -> Result<StopResult, CliError> {
        Ok(self.0.manager.stop(instance.uuid).await?)
    }

    async fn restart(&self, instance: Instance) -> Result<(), CliError> {
        Ok(self.0.manager.restart(instance.uuid).await?)
    }

    async fn remove(&self, instance: Instance) -> Result<(), CliError> {
        self.0.manager.remove(instance.uuid).await?;
        self.0.reload_firewall_after("instance removed").await?;
        Ok(())
    }

    async fn rename(&self, instance: Instance, new_name: &str) -> Result<(), CliError> {
        Ok(self.0.manager.rename(instance.uuid, new_name).await?)
    }

    async fn copy(
        &self,
        source: Instance,
        request: bento_cli::CreateRequest,
    ) -> Result<Instance, CliError> {
        let (owner_id, spec) = create_spec(request);
        let request = self.0.new_request(owner_id, spec).await?;
        let instance = self.0.manager.copy(source.uuid, request).await?;
        self.0.reload_firewall_after("instance copied").await?;
        Ok(instance)
    }

    async fn resize(
        &self,
        instance: Instance,
        request: bento_cli::ResizeRequest,
    ) -> Result<(), CliError> {
        self.0
            .manager
            .resize(bento_lifecycle::ResizeRequest {
                uuid: instance.uuid,
                vcpu: request.vcpu.unwrap_or(instance.vcpu),
                memory_mib: request.memory_mib.unwrap_or(instance.memory_mib),
                disk_gib: request.disk_gib.unwrap_or(instance.disk_gib),
                nested: request.nested.unwrap_or(instance.nested),
            })
            .await?;
        Ok(())
    }

    async fn console(&self, _instance: Instance, _rw: &mut dyn ReadWrite) -> Result<(), CliError> {
        // The serial console is future work (SPEC 21.9).
        Err(
            io::Error::other("the serial console is not available; connect with ssh instead")
                .into(),
        )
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
/// seam boxes the store's errors, so without this a capacity refusal, a
/// taken name, or a missing row would reach the client as 500 instead of
/// 409 or 404 (SPEC 8.1, 10.2, 14.2).
pub(crate) fn api_lifecycle_error(error: bento_lifecycle::Error) -> ApiError {
    use bento_lifecycle::Error as E;
    // A request that conflicts with the instance or the host is 409; a disk
    // shrink is a bad value (SPEC 14.2, 10.3, 7.3, 6.6).
    let status = match &error {
        E::RenameNeedsStop { .. }
        | E::CopySourceRunning { .. }
        | E::CopyAcrossMachines { .. }
        | E::NestedUnavailable(_)
        | E::StillProvisioning(_)
        | E::ImageRetired(_)
        | E::NoImageOnHost { .. } => Some(StatusCode::CONFLICT),
        E::DiskShrink { .. } | E::DiskTooSmall { .. } | E::Invalid(_) => {
            Some(StatusCode::BAD_REQUEST)
        }
        _ => None,
    };
    if let Some(status) = status {
        return Box::new(ApiStatusError::new(status, error.to_string()));
    }
    let mut candidate: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(current) = candidate {
        if let Some(store_error) = current.downcast_ref::<StoreError>()
            && let Some(translated) = api_store_error_ref(store_error)
        {
            return translated;
        }
        candidate = current.source();
    }
    Box::new(error)
}

#[async_trait]
impl bento_api::Lifecycle for ApiBackend {
    async fn create(&self, owner: User, spec: bento_api::CreateSpec) -> Result<Instance, ApiError> {
        let request = self.0.new_request(owner.id, spec).await?;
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
        self.0
            .manager
            .restart(uuid)
            .await
            .map_err(api_lifecycle_error)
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
            .manager
            .resize(bento_lifecycle::ResizeRequest {
                uuid,
                vcpu: spec.vcpu,
                memory_mib: spec.memory_mib,
                disk_gib: spec.disk_gib,
                nested: spec.nested,
            })
            .await
            .map_err(api_lifecycle_error)?;
        Ok(())
    }
    async fn set_http_port(&self, uuid: InstanceId, port: u16) -> Result<(), ApiError> {
        self.0.store.set_http_port(uuid, port).await?;
        self.0.reload_firewall_after("port stored").await?;
        Ok(())
    }
    async fn set_visibility(
        &self,
        uuid: InstanceId,
        visibility: Visibility,
    ) -> Result<(), ApiError> {
        self.0.store.set_visibility(uuid, visibility).await?;
        self.0.reload_firewall_after("visibility stored").await?;
        Ok(())
    }
}
