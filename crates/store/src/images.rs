use bento_types::{
    Arch, ArchStatus, Checksum, HostId, Image, ImageHolder, ImageSource, ImageStatus, ImageVersion,
};
use rusqlite::{OptionalExtension, params};

use crate::instances::parse_enum;
use crate::{Error, Result, Store, format_time, get_opt_u64, get_u64, parse_time, to_sql_int};

const VERSION_COLUMNS: &str =
    "v.checksum, v.image_name, v.arch, v.size, v.virtual_size, v.fetched_at";

/// A version one machine holds, and whether it is that machine's current
/// version of its image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldVersion {
    pub version: ImageVersion,
    pub current: bool,
}

impl Store {
    /// Makes the stored allowlist equal the configured one (SPEC 7.1).
    /// Sources are replaced; an image no longer configured keeps its row
    /// with no sources, so its versions and instances stay valid.
    pub async fn sync_allowlist(&self, images: Vec<Image>) -> Result<()> {
        self.with_tx(move |tx| {
            tx.execute("DELETE FROM image_sources", [])?;
            for image in &images {
                tx.execute(
                    "INSERT INTO images (name) VALUES (?) ON CONFLICT(name) DO NOTHING",
                    [&image.name],
                )?;
                for source in &image.sources {
                    tx.execute(
                        "INSERT INTO image_sources (image_name, arch, url, pinned_checksum) \
                         VALUES (?, ?, ?, ?)",
                        params![
                            image.name,
                            source.arch.as_str(),
                            source.url,
                            source.pinned.as_ref().map(|pin| pin.hex())
                        ],
                    )?;
                }
            }
            Ok(())
        })
        .await
    }

    pub async fn image(&self, name: impl Into<String>) -> Result<Image> {
        let name = name.into();
        self.with_conn(move |conn| {
            let exists: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM images WHERE name = ?)",
                [&name],
                |row| row.get(0),
            )?;
            if !exists {
                return Err(Error::NotFound);
            }
            Ok(Image {
                sources: sources_of(conn, &name)?,
                name,
            })
        })
        .await
    }

    /// The allowlist for the `images` command (SPEC 7.7), by name.
    pub async fn images(&self) -> Result<Vec<Image>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare("SELECT name FROM images ORDER BY name")?;
            let names = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            names
                .into_iter()
                .map(|name| {
                    Ok(Image {
                        sources: sources_of(conn, &name)?,
                        name,
                    })
                })
                .collect()
        })
        .await
    }

    /// Records that one machine holds a version, and with `current` makes
    /// it that machine's current version of the image, in one
    /// transaction. The version row is added when new; its architecture
    /// is the reporting machine's (SPEC 7.4). A machine keeps every
    /// version an overlay of its own is backed by, so this never removes
    /// another version.
    pub async fn record_host_image(
        &self,
        host_id: HostId,
        version: ImageVersion,
        current: bool,
    ) -> Result<()> {
        let clock = self.clock.clone();
        self.with_tx(move |tx| {
            tx.execute(
                "INSERT INTO image_versions \
                 (checksum, image_name, arch, size, virtual_size, fetched_at) \
                 VALUES (?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(checksum) DO UPDATE SET \
                   virtual_size = COALESCE(image_versions.virtual_size, excluded.virtual_size)",
                params![
                    version.checksum.hex(),
                    version.image_name,
                    version.arch.as_str(),
                    to_sql_int(version.size)?,
                    version.virtual_size.map(to_sql_int).transpose()?,
                    format_time(version.fetched_at)?,
                ],
            )?;
            tx.execute(
                "INSERT INTO host_images (host_id, image_name, checksum, verified_at) \
                 VALUES (?, ?, ?, ?) \
                 ON CONFLICT(host_id, checksum) DO UPDATE SET verified_at = excluded.verified_at",
                params![
                    host_id,
                    version.image_name,
                    version.checksum.hex(),
                    format_time(clock.now())?
                ],
            )?;
            if current {
                tx.execute(
                    "UPDATE host_images SET current = 0 \
                     WHERE host_id = ? AND image_name = ? AND checksum <> ?",
                    params![host_id, version.image_name, version.checksum.hex()],
                )?;
                tx.execute(
                    "UPDATE host_images SET current = 1 WHERE host_id = ? AND checksum = ?",
                    params![host_id, version.checksum.hex()],
                )?;
            }
            Ok(())
        })
        .await
    }

    /// The version a machine uses for a new instance of an image.
    pub async fn host_current_version(
        &self,
        host_id: HostId,
        image_name: impl Into<String>,
    ) -> Result<Option<ImageVersion>> {
        let image_name = image_name.into();
        self.with_conn(move |conn| Ok(current_version_of(conn, host_id, &image_name)?))
            .await
    }

    /// One version by checksum, whichever machine holds it.
    pub async fn image_version(&self, checksum: &Checksum) -> Result<ImageVersion> {
        let checksum = checksum.hex().to_owned();
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {VERSION_COLUMNS} FROM image_versions v WHERE v.checksum = ?"),
                [checksum],
                scan_version,
            )
            .optional()?
            .ok_or(Error::NotFound)
        })
        .await
    }

    /// Every version one machine holds, newest first.
    pub async fn host_versions(&self, host_id: HostId) -> Result<Vec<HeldVersion>> {
        self.with_conn(move |conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {VERSION_COLUMNS}, h.current FROM host_images h \
                 JOIN image_versions v ON v.checksum = h.checksum \
                 WHERE h.host_id = ? ORDER BY v.fetched_at DESC, v.checksum"
            ))?;
            let rows = statement.query_map([host_id], |row| {
                Ok(HeldVersion {
                    version: scan_version(row)?,
                    current: row.get(6)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
    }

    /// Versions a machine holds that it may delete: not current there and
    /// not the base of an instance on it (SPEC 7.5).
    pub async fn unused_image_versions(&self, host_id: HostId) -> Result<Vec<ImageVersion>> {
        self.with_conn(move |conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {VERSION_COLUMNS} FROM host_images h \
                 JOIN image_versions v ON v.checksum = h.checksum \
                 WHERE h.host_id = ?1 AND h.current = 0 \
                   AND NOT EXISTS (SELECT 1 FROM instances i \
                                   WHERE i.host_id = ?1 AND i.base_checksum = h.checksum) \
                 ORDER BY v.fetched_at, v.checksum"
            ))?;
            let rows = statement.query_map([host_id], scan_version)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
    }

    /// Records that a machine deleted a version's file. The version row
    /// goes too once no machine holds it and no instance is based on it.
    pub async fn release_host_image(&self, host_id: HostId, checksum: &Checksum) -> Result<()> {
        let checksum = checksum.hex().to_owned();
        self.with_tx(move |tx| {
            tx.execute(
                "DELETE FROM host_images WHERE host_id = ? AND checksum = ?",
                params![host_id, checksum],
            )?;
            tx.execute(
                "DELETE FROM image_versions WHERE checksum = ?1 \
                 AND NOT EXISTS (SELECT 1 FROM host_images WHERE checksum = ?1) \
                 AND NOT EXISTS (SELECT 1 FROM instances WHERE base_checksum = ?1)",
                [&checksum],
            )?;
            Ok(())
        })
        .await
    }

    /// The architectures of the machines that take new instances.
    pub async fn fleet_arches(&self) -> Result<Vec<Arch>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT DISTINCT o.arch FROM host_observations o JOIN hosts h ON h.id = o.host_id \
                 WHERE h.enabled = 1 AND h.placement = 'active' AND o.arch IS NOT NULL \
                 ORDER BY o.arch",
            )?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            Ok(rows
                .collect::<rusqlite::Result<Vec<_>>>()?
                .iter()
                .filter_map(|text| text.parse().ok())
                .collect())
        })
        .await
    }

    /// The `images` view: every allowlist entry by architecture (SPEC 7.7).
    pub async fn image_status(&self) -> Result<Vec<ImageStatus>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare("SELECT name FROM images ORDER BY name")?;
            let names = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut status = Vec::with_capacity(names.len());
            for name in names {
                let mut arches = Vec::new();
                for source in sources_of(conn, &name)? {
                    arches.push(arch_status(conn, &name, source)?);
                }
                status.push(ImageStatus { name, arches });
            }
            Ok(status)
        })
        .await
    }
}

fn arch_status(conn: &rusqlite::Connection, name: &str, source: ImageSource) -> Result<ArchStatus> {
    let mut statement = conn.prepare(
        "SELECT hosts.name, h.checksum FROM host_images h \
         JOIN hosts ON hosts.id = h.host_id \
         JOIN image_versions v ON v.checksum = h.checksum \
         WHERE h.current = 1 AND h.image_name = ? AND v.arch = ? ORDER BY hosts.name",
    )?;
    let holders = statement
        .query_map(params![name, source.arch.as_str()], |row| {
            Ok(ImageHolder {
                host: row.get(0)?,
                checksum: parse_enum(1, &row.get::<_, String>(1)?)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let older_instances = conn.query_row(
        "SELECT COUNT(*) FROM instances i WHERE i.image_name = ?1 AND i.arch = ?2 \
         AND NOT EXISTS (SELECT 1 FROM host_images c WHERE c.host_id = i.host_id \
                         AND c.image_name = i.image_name AND c.current = 1 \
                         AND c.checksum = i.base_checksum)",
        params![name, source.arch.as_str()],
        |row| get_u64(row, 0),
    )?;
    Ok(ArchStatus {
        arch: source.arch,
        url: source.url,
        pinned: source.pinned,
        holders,
        older_instances,
    })
}

fn sources_of(conn: &rusqlite::Connection, name: &str) -> Result<Vec<ImageSource>> {
    let mut statement = conn.prepare(
        "SELECT arch, url, pinned_checksum FROM image_sources WHERE image_name = ? ORDER BY arch",
    )?;
    let rows = statement.query_map([name], |row| {
        let pinned: Option<String> = row.get(2)?;
        Ok(ImageSource {
            arch: parse_enum::<Arch>(0, &row.get::<_, String>(0)?)?,
            url: row.get(1)?,
            pinned: pinned.map(|text| parse_enum(2, &text)).transpose()?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn current_version_of(
    conn: &rusqlite::Connection,
    host_id: HostId,
    image_name: &str,
) -> rusqlite::Result<Option<ImageVersion>> {
    conn.query_row(
        &format!(
            "SELECT {VERSION_COLUMNS} FROM host_images h \
                 JOIN image_versions v ON v.checksum = h.checksum \
                 WHERE h.host_id = ? AND h.image_name = ? AND h.current = 1"
        ),
        params![host_id, image_name],
        scan_version,
    )
    .optional()
}

fn scan_version(row: &rusqlite::Row<'_>) -> rusqlite::Result<ImageVersion> {
    let fetched: String = row.get(5)?;
    Ok(ImageVersion {
        checksum: parse_enum(0, &row.get::<_, String>(0)?)?,
        image_name: row.get(1)?,
        arch: parse_enum(2, &row.get::<_, String>(2)?)?,
        size: get_u64(row, 3)?,
        virtual_size: get_opt_u64(row, 4)?,
        fetched_at: parse_time(5, &fetched)?,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bento_types::{Arch, Capacity, Checksum, Image, ImageSource};

    use crate::tests::{new_test_store, seed_store, test_instance, test_version};

    fn source(arch: Arch, url: &str) -> ImageSource {
        ImageSource {
            arch,
            url: url.into(),
            pinned: None,
        }
    }

    fn newer(byte: u8) -> bento_types::ImageVersion {
        bento_types::ImageVersion {
            checksum: Checksum::filled(byte),
            fetched_at: time::macros::datetime!(2026-02-01 0:00 UTC),
            ..test_version()
        }
    }

    #[tokio::test]
    async fn a_new_current_version_replaces_the_old_one_and_keeps_it_held() {
        let store = new_test_store().await;
        let (_, host) = seed_store(&store).await;
        store
            .record_host_image(host.id, newer(0xbb), true)
            .await
            .unwrap();

        let current = store
            .host_current_version(host.id, "debian-13")
            .await
            .unwrap();
        assert_eq!(current.unwrap().checksum, Checksum::filled(0xbb));
        let held = store.host_versions(host.id).await.unwrap();
        assert_eq!(held.len(), 2);
        assert_eq!(held.iter().filter(|held| held.current).count(), 1);

        // Recording an older version without `current` changes nothing.
        store
            .record_host_image(host.id, test_version(), false)
            .await
            .unwrap();
        let current = store
            .host_current_version(host.id, "debian-13")
            .await
            .unwrap();
        assert_eq!(current.unwrap().checksum, Checksum::filled(0xbb));
    }

    #[tokio::test]
    async fn only_a_version_that_is_neither_current_nor_a_base_is_unused() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        store
            .record_host_image(host.id, newer(0xbb), true)
            .await
            .unwrap();
        // 0xaa is no longer current.
        let unused = store.unused_image_versions(host.id).await.unwrap();
        assert_eq!(unused.len(), 1);

        store
            .create_instance(
                test_instance(1, "web", &owner, &host),
                Duration::ZERO,
                Capacity::unbounded(),
            )
            .await
            .unwrap();
        assert!(
            store
                .unused_image_versions(host.id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn releasing_the_last_holder_removes_the_version_unless_an_instance_uses_it() {
        let store = new_test_store().await;
        let (_, host) = seed_store(&store).await;
        store
            .record_host_image(host.id, newer(0xbb), true)
            .await
            .unwrap();

        store
            .release_host_image(host.id, &Checksum::filled(0xaa))
            .await
            .unwrap();
        assert!(matches!(
            store.image_version(&Checksum::filled(0xaa)).await,
            Err(crate::Error::NotFound)
        ));
        assert!(store.image_version(&Checksum::filled(0xbb)).await.is_ok());
    }

    #[tokio::test]
    async fn syncing_the_allowlist_retires_an_image_that_left_the_configuration() {
        let store = new_test_store().await;
        let (_, host) = seed_store(&store).await;
        store
            .sync_allowlist(vec![Image {
                name: "ubuntu-24".into(),
                sources: vec![
                    source(Arch::X86_64, "https://images.example.org/u-amd64.qcow2"),
                    source(Arch::Aarch64, "https://images.example.org/u-arm64.qcow2"),
                ],
            }])
            .await
            .unwrap();

        let debian = store.image("debian-13").await.unwrap();
        assert!(debian.is_retired());
        assert_eq!(store.image("ubuntu-24").await.unwrap().sources.len(), 2);
        // Its version and the machine's hold on it survive.
        assert!(
            store
                .host_current_version(host.id, "debian-13")
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn the_status_counts_instances_on_an_older_version_per_architecture() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        store
            .sync_allowlist(vec![Image {
                name: "debian-13".into(),
                sources: vec![
                    source(Arch::X86_64, "https://images.example.org/d-amd64.qcow2"),
                    source(Arch::Aarch64, "https://images.example.org/d-arm64.qcow2"),
                ],
            }])
            .await
            .unwrap();
        store
            .create_instance(
                test_instance(1, "web", &owner, &host),
                Duration::ZERO,
                Capacity::unbounded(),
            )
            .await
            .unwrap();
        let status = store.image_status().await.unwrap();
        let x86 = &status[0].arches[1];
        let arm = &status[0].arches[0];
        assert_eq!((arm.arch, x86.arch), (Arch::Aarch64, Arch::X86_64));
        assert_eq!(x86.holders.len(), 1);
        assert_eq!(x86.holders[0].host, "host1");
        assert_eq!(x86.older_instances, 0);
        assert!(arm.holders.is_empty());

        store
            .record_host_image(host.id, newer(0xbb), true)
            .await
            .unwrap();
        let status = store.image_status().await.unwrap();
        assert_eq!(status[0].arches[1].older_instances, 1);
    }
}
