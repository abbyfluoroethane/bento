//! Image database of the controller's machine for the image store.

use async_trait::async_trait;
use bento_images::{DB, DynError as ImagesError};
use bento_store::Store;
use bento_types::{Checksum, HostId, Image, ImageVersion};

/// The image database of one machine (host row `host_id`) (SPEC 7.4).
pub(crate) struct ImageDb {
    pub(crate) store: Store,
    pub(crate) host_id: HostId,
}

#[async_trait]
impl DB for ImageDb {
    async fn images(&self) -> Result<Vec<Image>, ImagesError> {
        Ok(self.store.images().await?)
    }

    async fn current(&self, image_name: &str) -> Result<Option<ImageVersion>, ImagesError> {
        Ok(self
            .store
            .host_current_version(self.host_id, image_name)
            .await?)
    }

    async fn record(&self, version: ImageVersion, current: bool) -> Result<(), ImagesError> {
        Ok(self
            .store
            .record_host_image(self.host_id, version, current)
            .await?)
    }

    async fn unused(&self) -> Result<Vec<ImageVersion>, ImagesError> {
        Ok(self.store.unused_image_versions(self.host_id).await?)
    }

    async fn release(&self, checksum: &Checksum) -> Result<(), ImagesError> {
        Ok(self
            .store
            .release_host_image(self.host_id, checksum)
            .await?)
    }
}
