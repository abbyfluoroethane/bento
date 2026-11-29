//! Shared fixtures for tests that need an image the host already holds.

use bento_store::Store;
use bento_types::{Arch, Checksum, Image, ImageSource, ImageVersion};
use time::OffsetDateTime;

/// The architecture of the machine running the tests.
pub(crate) fn host_arch() -> Arch {
    Arch::host().unwrap_or(Arch::X86_64)
}

/// The checksum `seed_image` gives its version.
pub(crate) fn seeded_checksum() -> Checksum {
    Checksum::filled(0xaa)
}

/// Allows `debian-13` for this machine's architecture and makes host
/// `host_id` hold a current version of it.
pub(crate) async fn seed_image(store: &Store, host_id: i64) {
    store
        .sync_allowlist(vec![Image {
            name: "debian-13".into(),
            sources: vec![ImageSource {
                arch: host_arch(),
                url: "https://images.example.org/debian-13".into(),
                pinned: None,
            }],
        }])
        .await
        .unwrap();
    store
        .record_host_image(
            host_id,
            ImageVersion {
                checksum: seeded_checksum(),
                image_name: "debian-13".into(),
                arch: host_arch(),
                size: 1,
                virtual_size: Some(1 << 30),
                fetched_at: OffsetDateTime::now_utc(),
            },
            true,
        )
        .await
        .unwrap();
}
