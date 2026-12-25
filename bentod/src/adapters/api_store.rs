//! The HTTP API's view of the store.

use std::path::Path;

use async_trait::async_trait;
use bento_api::{BackendError as ApiError, StoreError as ApiStoreError};
use bento_store::{Error as StoreError, Store};
use bento_types::{HostId, Image, Instance, InstanceId, Share, SshKey, User, UserId};

/// The store as the HTTP API sees it.
pub(crate) struct ApiStore(pub(crate) Store);

/// The API's own error for a store error that has its own HTTP answer
/// (404, 409, and so on). Any other store error has none and becomes a 500.
pub(super) fn api_store_error(error: &StoreError) -> Option<ApiStoreError> {
    Some(match error {
        StoreError::NotFound => ApiStoreError::NotFound,
        StoreError::NameTaken => ApiStoreError::NameTaken,
        StoreError::SshKeyTaken => ApiStoreError::SshKeyTaken,
        StoreError::NoPlacement { reasons } => ApiStoreError::NoPlacement {
            reasons: reasons.clone(),
        },
        StoreError::Capacity {
            resource,
            used,
            requested,
            limit,
        } => ApiStoreError::Capacity {
            resource: resource.to_string(),
            used: *used,
            requested: *requested,
            limit: *limit,
        },
        StoreError::NameCooldown { name, remaining } => ApiStoreError::NameCooldown {
            name: name.clone(),
            remaining: *remaining,
        },
        _ => return None,
    })
}

/// A store error as the API's backend error.
pub(super) fn backend_error(error: StoreError) -> ApiError {
    match api_store_error(&error) {
        Some(translated) => ApiError::Store(translated),
        None => ApiError::other(error),
    }
}

/// `store_call().await.api()` turns a store error into the API's.
trait IntoApi<T> {
    fn api(self) -> Result<T, ApiError>;
}

impl<T> IntoApi<T> for Result<T, StoreError> {
    fn api(self) -> Result<T, ApiError> {
        self.map_err(backend_error)
    }
}

#[async_trait]
impl bento_api::Store for ApiStore {
    async fn user_by_id(&self, id: UserId) -> Result<User, ApiError> {
        self.0.user_by_id(id).await.api()
    }
    async fn user_by_name(&self, name: &str) -> Result<User, ApiError> {
        self.0.user_by_name(name).await.api()
    }
    async fn users(&self) -> Result<Vec<User>, ApiError> {
        self.0.users().await.api()
    }
    async fn usage_for(&self, user_id: UserId) -> Result<bento_store::Usage, ApiError> {
        self.0.usage_for(user_id).await.api()
    }
    async fn host_name(&self, id: HostId) -> Result<String, ApiError> {
        self.0.host(id).await.map(|host| host.name).api()
    }
    async fn instance(&self, uuid: InstanceId) -> Result<Instance, ApiError> {
        self.0.instance(uuid).await.api()
    }
    async fn instances_by_owner(&self, owner_id: UserId) -> Result<Vec<Instance>, ApiError> {
        self.0.instances_by_owner(owner_id).await.api()
    }
    async fn instances_shared_with(&self, user_id: UserId) -> Result<Vec<Instance>, ApiError> {
        self.0.instances_shared_with(user_id).await.api()
    }
    async fn instances(&self) -> Result<Vec<Instance>, ApiError> {
        self.0.instances().await.api()
    }
    async fn access_for(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<Option<bento_types::Access>, ApiError> {
        self.0.access_for(instance_uuid, user_id).await.api()
    }
    async fn add_share(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
        level: bento_types::Access,
    ) -> Result<(), ApiError> {
        self.0.add_share(instance_uuid, user_id, level).await.api()
    }
    async fn set_everyone_share(
        &self,
        instance_uuid: InstanceId,
        level: Option<bento_types::Access>,
    ) -> Result<(), ApiError> {
        self.0.set_everyone_share(instance_uuid, level).await.api()
    }
    async fn everyone_share(
        &self,
        instance_uuid: InstanceId,
    ) -> Result<Option<bento_types::Access>, ApiError> {
        self.0.everyone_share(instance_uuid).await.api()
    }
    async fn remove_share(
        &self,
        instance_uuid: InstanceId,
        user_id: UserId,
    ) -> Result<(), ApiError> {
        self.0.remove_share(instance_uuid, user_id).await.api()
    }
    async fn shares_for(&self, instance_uuid: InstanceId) -> Result<Vec<Share>, ApiError> {
        self.0.shares_for(instance_uuid).await.api()
    }
    async fn images(&self) -> Result<Vec<Image>, ApiError> {
        self.0.images().await.api()
    }
    async fn image_status(&self) -> Result<Vec<bento_types::ImageStatus>, ApiError> {
        self.0.image_status().await.api()
    }
    async fn fleet_arches(&self) -> Result<Vec<bento_types::Arch>, ApiError> {
        self.0.fleet_arches().await.api()
    }
    async fn add_ssh_key(
        &self,
        user_id: UserId,
        public_key: &str,
        fingerprint: &str,
        comment: &str,
    ) -> Result<i64, ApiError> {
        self.0
            .add_ssh_key(user_id, public_key, fingerprint, comment)
            .await
            .api()
    }
    async fn ssh_keys_for_user(&self, user_id: UserId) -> Result<Vec<SshKey>, ApiError> {
        self.0.ssh_keys_for_user(user_id).await.api()
    }
    async fn delete_ssh_key(&self, user_id: UserId, key_id: i64) -> Result<(), ApiError> {
        self.0.delete_ssh_key(user_id, key_id).await.api()
    }
    async fn dump_db(&self, destination: &Path) -> Result<(), ApiError> {
        self.0.dump_db(destination).await.api()
    }
}
