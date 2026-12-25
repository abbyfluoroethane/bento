use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use bento_types::{Arch, Checksum, ImageSource, ImageVersion};
use futures::StreamExt;
use reqwest::{Method, Request, Url};
use sha2::{Digest, Sha256};
use tempfile::{Builder, TempPath};
use time::OffsetDateTime;
use tokio::io::AsyncWriteExt;

use crate::store::{Error, Result, Store, dependency, io_error, joined};

/// The temporary name of a download in progress. A runner removes leftovers
/// at start.
pub const DOWNLOAD_PREFIX: &str = "download-";

/// One version this machine now holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub checksum: Checksum,
    pub size: u64,
    /// The disk size a guest sees, when `qemu-img info` answered.
    pub virtual_size: Option<u64>,
    /// `false` when the bytes had to be downloaded.
    pub already_present: bool,
}

impl Store {
    /// Fetches the source for `arch` of every allowlisted image, then
    /// collects unused versions. An image with no source
    /// for `arch` is skipped. The store lock never covers a download.
    pub async fn fetch_images(&self, arch: Arch) -> Result<()> {
        tokio::fs::create_dir_all(&self.dir)
            .await
            .map_err(|error| io_error("create image directory", error))?;
        let images = self
            .db
            .images()
            .await
            .map_err(|error| dependency("list allowlist", error))?;
        let mut errors = Vec::new();
        for image in images {
            let Some(source) = image.source(arch) else {
                tracing::info!(image = %image.name, %arch, "no source for this architecture, skipped");
                continue;
            };
            if let Err(error) = self.fetch_current(&image.name, arch, source).await {
                errors.push(Error::Fetch {
                    image: image.name.clone(),
                    source: Box::new(error),
                });
            }
        }
        if let Err(error) = self.collect().await {
            errors.push(error);
        }
        joined(errors)
    }

    /// Refreshes one allowlist entry for `arch`.
    pub async fn fetch_named(&self, name: &str, arch: Arch) -> Result<()> {
        let image = self
            .db
            .images()
            .await
            .map_err(|error| dependency("list allowlist", error))?
            .into_iter()
            .find(|image| image.name == name)
            .ok_or_else(|| Error::UnknownImage(name.to_owned()))?;
        let source = image.source(arch).ok_or_else(|| Error::NoSource {
            image: name.to_owned(),
            arch,
        })?;
        self.fetch_current(name, arch, source).await
    }

    /// Fetches one source and makes the result this machine's current
    /// version. An unpinned source whose content changed is stored under
    /// its new checksum and a warning names both.
    async fn fetch_current(&self, name: &str, arch: Arch, source: &ImageSource) -> Result<()> {
        let fetched = self.fetch(source).await?;
        let previous = self
            .db
            .current(name)
            .await
            .map_err(|error| dependency("read current version", error))?;
        if source.pinned.is_none()
            && let Some(previous) = previous
            && previous.checksum != fetched.checksum
        {
            tracing::warn!(
                image = name,
                previous = %previous.checksum,
                new = %fetched.checksum,
                "unpinned image content changed"
            );
        }
        self.db
            .record(
                ImageVersion {
                    checksum: fetched.checksum,
                    image_name: name.to_owned(),
                    arch,
                    size: fetched.size,
                    virtual_size: fetched.virtual_size,
                    fetched_at: OffsetDateTime::now_utc(),
                },
                true,
            )
            .await
            .map_err(|error| dependency("record version", error))
    }

    /// Keeps `have` when this machine holds it, otherwise fetches what the
    /// source serves now. A held version stays because overlays are backed
    /// by it.
    pub async fn ensure(&self, source: &ImageSource, have: Option<&Checksum>) -> Result<Fetched> {
        if let Some(have) = have {
            let path = self.path(have);
            if let Ok(metadata) = tokio::fs::metadata(&path).await
                && metadata.is_file()
            {
                return Ok(Fetched {
                    checksum: have.clone(),
                    size: metadata.len(),
                    virtual_size: self.virtual_size(&path).await,
                    already_present: true,
                });
            }
        }
        self.fetch(source).await
    }

    /// Downloads a source and stores it at its content address. A pinned
    /// source whose bytes differ is rejected before anything is stored.
    pub async fn fetch(&self, source: &ImageSource) -> Result<Fetched> {
        tokio::fs::create_dir_all(&self.dir)
            .await
            .map_err(|error| io_error("create image directory", error))?;
        let url = Url::parse(&source.url).map_err(|error| Error::BadUrl {
            url: source.url.clone(),
            source: Box::new(error),
        })?;
        let response = self
            .client
            .do_request(Request::new(Method::GET, url))
            .await
            .map_err(|error| Error::Download {
                url: source.url.clone(),
                source: error,
            })?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(Error::BadStatus {
                url: source.url.clone(),
                status: response.status().as_u16(),
            });
        }

        // The download lands on a temporary name in the image directory so
        // the final rename is atomic.
        let (file, temporary_path) = Builder::new()
            .prefix(DOWNLOAD_PREFIX)
            .tempfile_in(&self.dir)
            .map_err(|error| io_error("create temporary file", error))?
            .into_parts();
        let mut file = tokio::fs::File::from_std(file);
        let mut hash = Sha256::new();
        let mut size = 0_u64;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| Error::Download {
                url: source.url.clone(),
                source: Box::new(error),
            })?;
            file.write_all(&chunk)
                .await
                .map_err(|error| io_error(format!("download {}", source.url), error))?;
            hash.update(&chunk);
            size = size.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        }
        file.flush()
            .await
            .map_err(|error| io_error("write temporary file", error))?;
        drop(file);
        let checksum = Checksum::from_digest(&hash.finalize().into());

        if let Some(pinned) = &source.pinned
            && *pinned != checksum
        {
            return Err(Error::PinMismatch {
                pinned: pinned.clone(),
                downloaded: checksum,
            });
        }

        // Finish in a task so a dropped caller cannot stop half way.
        let store = self.clone();
        tokio::spawn(async move { store.commit(temporary_path, checksum, size).await })
            .await
            .map_err(Error::Task)?
    }

    /// Moves a finished download to its content address, under the store
    /// lock.
    async fn commit(
        &self,
        temporary_path: TempPath,
        checksum: Checksum,
        size: u64,
    ) -> Result<Fetched> {
        let _guard = self.acquire_lock().await?;
        let path = self.path(&checksum);
        // The name is the content, so a stored file must be as long as the
        // download just hashed. A shorter one is what a power loss leaves
        // when the data was never synced.
        let usable = match tokio::fs::metadata(&path).await {
            Ok(metadata) => metadata.len() == size,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(io_error(format!("stat {}", path.display()), error)),
        };
        if usable {
            drop(temporary_path);
        } else {
            persist(temporary_path, &path)?;
        }
        Ok(Fetched {
            virtual_size: self.virtual_size(&path).await,
            checksum,
            size,
            already_present: usable,
        })
    }

    /// The disk size from `qemu-img info`. A file qemu-img cannot read
    /// reports none; the create refuses it later.
    async fn virtual_size(&self, path: &Path) -> Option<u64> {
        let args = ["info", "--output=json"]
            .map(std::ffi::OsString::from)
            .into_iter()
            .chain([path.as_os_str().to_owned()])
            .collect::<Vec<_>>();
        let output = self
            .runner
            .run(&self.qemu_img.to_string_lossy(), &args)
            .await
            .inspect_err(|error| {
                tracing::warn!(path = %path.display(), error = %error, "qemu-img info failed");
            })
            .ok()?;
        serde_json::from_slice::<serde_json::Value>(&output)
            .ok()?
            .get("virtual-size")?
            .as_u64()
    }

    /// Deletes the versions this machine no longer needs: not current, not
    /// the base of an instance, and not the backing file of a disk here. It holds the lock for the whole pass,
    /// so a concurrent overlay create cannot lose its backing file.
    async fn collect(&self) -> Result<()> {
        let _guard = self.acquire_lock().await?;
        let unused = self
            .db
            .unused()
            .await
            .map_err(|error| dependency("list unused versions", error))?;
        if unused.is_empty() {
            return Ok(());
        }
        let backing = self.backing_files().await?;
        let mut errors = Vec::new();
        for version in unused {
            // The version keeps its row, so a later pass deletes it once
            // the disk is gone.
            if backing.contains(OsStr::new(&version.checksum.file_name())) {
                tracing::warn!(
                    image = %version.image_name,
                    checksum = %version.checksum,
                    "image version kept: a disk that no instance names still uses it"
                );
                continue;
            }
            if let Err(error) = self.db.release(&version.checksum).await {
                errors.push(dependency(format!("release {}", version.checksum), error));
                continue;
            }
            let path = self.path(&version.checksum);
            if let Err(error) = tokio::fs::remove_file(&path).await
                && error.kind() != std::io::ErrorKind::NotFound
            {
                errors.push(io_error(format!("delete {}", path.display()), error));
                continue;
            }
            tracing::info!(
                image = %version.image_name,
                checksum = %version.checksum,
                "deleted unused image version"
            );
        }
        joined(errors)
    }

    /// Deletes one version file on a machine that has no database; the
    /// controller decided it is unused. It refuses with
    /// [`Error::InUse`] when a disk here is backed by it, because the
    /// controller can only judge by its rows. Returns whether a file was
    /// there. It takes the store lock, so an overlay create cannot lose
    /// its backing file.
    pub async fn release_file(&self, checksum: &Checksum) -> Result<bool> {
        let _guard = self.acquire_lock().await?;
        if self
            .backing_files()
            .await?
            .contains(OsStr::new(&checksum.file_name()))
        {
            return Err(Error::InUse(checksum.clone()));
        }
        let path = self.path(checksum);
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(io_error(format!("delete {}", path.display()), error)),
        }
    }
}

/// Stores a finished download at `path`. The stored file is never written
/// again, so the write bits go, and the data is on disk before the rename
/// makes the name durable.
fn persist(temporary_path: TempPath, path: &Path) -> Result<()> {
    std::fs::set_permissions(&temporary_path, std::fs::Permissions::from_mode(0o444))
        .map_err(|error| io_error("chmod image", error))?;
    sync(&temporary_path)?;
    temporary_path
        .persist(path)
        .map_err(|error| io_error(format!("store at {}", path.display()), error.error))?;
    if let Some(parent) = path.parent() {
        sync(parent)?;
    }
    Ok(())
}

fn sync(path: &Path) -> Result<()> {
    std::fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| io_error(format!("sync {}", path.display()), error))
}

/// The leftovers of downloads a crash cut short, for a runner to remove at
/// start.
pub fn stale_downloads(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(DOWNLOAD_PREFIX)
        })
        .map(|entry| entry.path())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    use bento_types::{Image, ImageSource};

    use super::*;
    use crate::test_support::{FakeClient, FakeDb, FakeResponse, FakeRunner, checksum_of, version};

    const URL: &str = "https://img.example/d13.qcow2";

    fn new_test_store(db: FakeDb, client: FakeClient) -> (Store, tempfile::TempDir) {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = Store::new(temp.path(), db)
            .with_http_client(client)
            .with_runner(FakeRunner::with_output(br#"{"virtual-size": 3221225472}"#));
        (store, temp)
    }

    fn image(name: &str, url: &str) -> Image {
        Image {
            name: name.into(),
            sources: vec![ImageSource {
                arch: Arch::X86_64,
                url: url.into(),
                pinned: None,
            }],
        }
    }

    fn serving(content: &str) -> FakeClient {
        FakeClient::with_response(URL, FakeResponse::ok(content))
    }

    #[tokio::test]
    async fn fetch_stores_a_read_only_version_and_records_it_as_current() {
        let content = "debian-13-content";
        let checksum = checksum_of(content);
        let db = FakeDb::new();
        db.set_images(vec![image("debian-13", URL)]);
        let (store, _temp) = new_test_store(db.clone(), serving(content));

        store
            .fetch_images(Arch::X86_64)
            .await
            .expect("fetch images");

        let path = store.path(&checksum);
        assert_eq!(std::fs::read(&path).unwrap(), content.as_bytes());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o222, 0, "stored versions must never be writable");
        let recorded = db.recorded();
        assert_eq!(recorded.len(), 1);
        let (version, current) = &recorded[0];
        assert!(current);
        assert_eq!(version.checksum, checksum);
        assert_eq!(version.arch, Arch::X86_64);
        assert_eq!(version.size, content.len() as u64);
        assert_eq!(version.virtual_size, Some(3 << 30));
        assert_ne!(version.fetched_at, OffsetDateTime::UNIX_EPOCH);
        assert!(std::fs::read_dir(store.dir()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(DOWNLOAD_PREFIX)
        }));
    }

    #[tokio::test]
    async fn a_pin_mismatch_stores_nothing() {
        let pinned = Checksum::filled(0x11);
        let db = FakeDb::new();
        let mut entry = image("pinned", URL);
        entry.sources[0].pinned = Some(pinned.clone());
        db.set_images(vec![entry]);
        let (store, _temp) = new_test_store(db.clone(), serving("tampered"));

        let error = store
            .fetch_images(Arch::X86_64)
            .await
            .expect_err("pin mismatch");

        let message = bento_types::error_chain(&error);
        assert!(message.contains(&pinned.to_string()), "{message}");
        assert!(
            message.contains(&checksum_of("tampered").to_string()),
            "{message}"
        );
        assert!(db.recorded().is_empty());
        assert!(!store.path(&checksum_of("tampered")).exists());
    }

    #[tokio::test]
    async fn a_matching_pin_in_any_spelling_is_accepted() {
        let checksum = checksum_of("trusted");
        let mut entry = image("pinned", URL);
        entry.sources[0].pinned = Some(
            format!("sha256:{}", checksum.hex().to_uppercase())
                .parse()
                .unwrap(),
        );
        let db = FakeDb::new();
        db.set_images(vec![entry]);
        let (store, _temp) = new_test_store(db.clone(), serving("trusted"));

        store
            .fetch_images(Arch::X86_64)
            .await
            .expect("fetch images");

        assert_eq!(db.recorded()[0].0.checksum, checksum);
    }

    #[tokio::test]
    async fn a_version_already_on_disk_is_not_written_again() {
        let content = "same-content";
        let (store, _temp) = new_test_store(FakeDb::new(), serving(content));
        std::fs::create_dir_all(store.dir()).unwrap();
        let path = store.path(&checksum_of(content));
        std::fs::write(&path, content).unwrap();
        let inode = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path).unwrap());

        let source = ImageSource {
            arch: Arch::X86_64,
            url: URL.into(),
            pinned: None,
        };
        let fetched = store.fetch(&source).await.unwrap();

        assert!(fetched.already_present);
        let after = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path).unwrap());
        assert_eq!(inode, after);
    }

    #[tokio::test]
    async fn a_torn_file_is_replaced() {
        let content = "complete-content";
        let (store, _temp) = new_test_store(FakeDb::new(), serving(content));
        std::fs::create_dir_all(store.dir()).unwrap();
        // What a power loss leaves: the name is durable, the data is not.
        std::fs::write(store.path(&checksum_of(content)), "compl").unwrap();

        let source = ImageSource {
            arch: Arch::X86_64,
            url: URL.into(),
            pinned: None,
        };
        let fetched = store.fetch(&source).await.unwrap();

        assert!(!fetched.already_present);
        assert_eq!(
            std::fs::read(store.path(&checksum_of(content))).unwrap(),
            content.as_bytes()
        );
    }

    #[tokio::test]
    async fn ensure_keeps_a_held_version_and_fetches_otherwise() {
        let held = Checksum::filled(0x42);
        let (store, _temp) = new_test_store(FakeDb::new(), serving("new-build"));
        std::fs::create_dir_all(store.dir()).unwrap();
        std::fs::write(store.path(&held), "old-build").unwrap();
        let source = ImageSource {
            arch: Arch::X86_64,
            url: URL.into(),
            pinned: None,
        };

        let kept = store.ensure(&source, Some(&held)).await.unwrap();
        assert_eq!(
            (kept.checksum.clone(), kept.already_present),
            (held.clone(), true)
        );
        assert_eq!(kept.size, "old-build".len() as u64);

        let fetched = store
            .ensure(&source, Some(&Checksum::filled(0x43)))
            .await
            .unwrap();
        assert_eq!(fetched.checksum, checksum_of("new-build"));
        assert!(!fetched.already_present);
    }

    #[tokio::test]
    async fn a_failed_record_leaves_the_file_for_the_next_fetch() {
        let content = "rollback-content";
        let db = FakeDb::new();
        db.set_images(vec![image("r", URL)]);
        db.fail_record(true);
        let (store, _temp) = new_test_store(db.clone(), serving(content));

        store
            .fetch_named("r", Arch::X86_64)
            .await
            .expect_err("record fails");

        // A file with no row is harmless; a row with no file would break
        // every instance created from it.
        assert!(store.path(&checksum_of(content)).exists());
        assert!(db.recorded().is_empty());
    }

    #[tokio::test]
    async fn an_unpinned_change_warns_with_both_checksums() {
        let old = checksum_of("v1");
        let new = checksum_of("v2");
        let db = FakeDb::new();
        db.set_images(vec![image("debian-13", URL)]);
        db.hold(version("debian-13", Arch::X86_64, old.clone()), true);
        let logs = Arc::new(Mutex::new(Vec::new()));
        let dispatch = tracing::Dispatch::new(crate::test_support::RecordingSubscriber::new(
            Arc::clone(&logs),
        ));
        let _default = tracing::dispatcher::set_default(&dispatch);
        let (store, _temp) = new_test_store(db.clone(), serving("v2"));

        store.fetch_images(Arch::X86_64).await.unwrap();

        let logs = logs.lock().unwrap().join("\n");
        assert!(logs.contains(&old.to_string()), "{logs}");
        assert!(logs.contains(&new.to_string()), "{logs}");
        assert!(logs.contains("WARN"), "{logs}");
        assert_eq!(db.current_checksum("debian-13"), Some(new));
    }

    #[tokio::test]
    async fn a_download_error_does_not_stop_the_other_images() {
        let db = FakeDb::new();
        db.set_images(vec![
            image("broken", "https://img.example/broken.qcow2"),
            image("fine", "https://img.example/fine.qcow2"),
        ]);
        let client = FakeClient::new(HashMap::from([
            (
                "https://img.example/broken.qcow2".into(),
                FakeResponse::status(500),
            ),
            (
                "https://img.example/fine.qcow2".into(),
                FakeResponse::ok("fine"),
            ),
        ]));
        let (store, _temp) = new_test_store(db.clone(), client);

        let error = store
            .fetch_images(Arch::X86_64)
            .await
            .expect_err("broken image");

        assert!(error.to_string().contains("broken"), "{error}");
        assert_eq!(db.current_checksum("fine"), Some(checksum_of("fine")));
    }

    #[tokio::test]
    async fn an_image_without_a_source_for_this_architecture_is_skipped() {
        let db = FakeDb::new();
        let mut arm_only = image("arm-only", URL);
        arm_only.sources[0].arch = Arch::Aarch64;
        let retired = Image {
            name: "retired".into(),
            sources: Vec::new(),
        };
        db.set_images(vec![arm_only, retired]);
        // No response is registered, so any download attempt fails.
        let (store, _temp) = new_test_store(db.clone(), FakeClient::new(HashMap::new()));

        store
            .fetch_images(Arch::X86_64)
            .await
            .expect("nothing to fetch here");

        assert!(db.recorded().is_empty());
        for name in ["arm-only", "retired"] {
            let error = store.fetch_named(name, Arch::X86_64).await.expect_err(name);
            assert!(matches!(error, Error::NoSource { .. }), "{error}");
        }
        let error = store
            .fetch_named("missing", Arch::X86_64)
            .await
            .expect_err("unknown");
        assert!(matches!(error, Error::UnknownImage(_)), "{error}");
    }

    // The store lock guards version creation and deletion only, never a
    // download: an overlay create must succeed while a download
    // is in flight.
    #[tokio::test]
    async fn fetching_does_not_hold_the_lock_during_the_download() {
        let existing = checksum_of("already-stored");
        let db = FakeDb::new();
        db.set_images(vec![image("debian-13", URL)]);
        let temp = tempfile::tempdir().unwrap();
        let store_slot = Arc::new(Mutex::new(None::<Arc<Store>>));
        let slot = Arc::clone(&store_slot);
        let backing = existing.clone();
        let client = FakeClient::with_callback(URL, FakeResponse::ok("new-image"), move || {
            let store = slot.lock().unwrap().clone().expect("store installed");
            let backing = backing.clone();
            async move {
                store
                    .create_overlay(&backing, store.dir().join("overlay.qcow2"), 10)
                    .await
            }
        });
        let store = Arc::new(
            Store::new(temp.path(), db.clone())
                .with_http_client(client)
                .with_runner(FakeRunner::default()),
        );
        *store_slot.lock().unwrap() = Some(Arc::clone(&store));
        std::fs::create_dir_all(store.dir()).unwrap();
        std::fs::write(store.path(&existing), "base").unwrap();

        // A deadlock hangs forever; the bound only needs to outlast a loaded CI machine.
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            store.fetch_images(Arch::X86_64),
        )
        .await
        .expect("lock scope deadlock")
        .expect("fetch images");

        assert_eq!(
            db.current_checksum("debian-13"),
            Some(checksum_of("new-image"))
        );
    }

    #[tokio::test]
    async fn collection_deletes_only_versions_the_database_calls_unused() {
        let current = checksum_of("cur");
        let older = checksum_of("old");
        let orphan = checksum_of("gone");
        let db = FakeDb::new();
        db.set_images(vec![image("debian-13", URL)]);
        db.hold(version("debian-13", Arch::X86_64, older.clone()), false);
        db.hold(version("debian-13", Arch::X86_64, orphan.clone()), false);
        db.set_in_use(&older);
        let (store, _temp) = new_test_store(db.clone(), serving("cur"));
        std::fs::create_dir_all(store.dir()).unwrap();
        for checksum in [&older, &orphan] {
            let path = store.path(checksum);
            std::fs::write(&path, checksum.to_string()).unwrap();
            std::fs::set_permissions(path, Permissions::from_mode(0o444)).unwrap();
        }

        store.fetch_images(Arch::X86_64).await.unwrap();

        assert_eq!(db.released(), vec![orphan.clone()]);
        assert!(store.path(&current).exists());
        assert!(store.path(&older).exists());
        assert!(!store.path(&orphan).exists());
    }

    #[tokio::test]
    async fn a_version_that_backs_a_disk_is_kept_whatever_the_database_says() {
        // A database restored from an older copy does not know every guest.
        let overlays = tempfile::tempdir().unwrap();
        let used = Checksum::filled(0x33);
        let spare = Checksum::filled(0x44);
        let db = FakeDb::new();
        db.hold(version("debian-13", Arch::X86_64, used.clone()), false);
        db.hold(version("debian-13", Arch::X86_64, spare.clone()), false);
        let (store, _temp) = new_test_store(db.clone(), serving(""));
        let store = store.with_overlay_dir(overlays.path());
        for checksum in [&used, &spare] {
            std::fs::write(store.path(checksum), "base").unwrap();
        }
        let overlay = overlays.path().join("guest.qcow2");
        std::fs::write(
            &overlay,
            crate::backing::tests::qcow2_backed_by(&store.path(&used)),
        )
        .unwrap();

        store.collect().await.unwrap();
        assert!(store.path(&used).exists());
        assert!(!store.path(&spare).exists());
        assert_eq!(db.released(), std::slice::from_ref(&spare));

        // A runner refuses the same request from its controller.
        assert!(matches!(
            store.release_file(&used).await,
            Err(Error::InUse(checksum)) if checksum == used
        ));
        assert!(store.path(&used).exists());

        // Once the disk is gone, the version can go.
        std::fs::remove_file(&overlay).unwrap();
        assert!(store.release_file(&used).await.unwrap());
    }

    #[tokio::test]
    async fn nothing_is_deleted_when_the_overlays_cannot_be_read() {
        let checksum = Checksum::filled(0x55);
        let db = FakeDb::new();
        db.hold(version("debian-13", Arch::X86_64, checksum.clone()), false);
        let (store, temp) = new_test_store(db.clone(), serving(""));
        let store = store.with_overlay_dir(temp.path().join("not-mounted"));
        std::fs::write(store.path(&checksum), "base").unwrap();

        assert!(store.collect().await.is_err());
        assert!(store.release_file(&checksum).await.is_err());

        assert!(store.path(&checksum).exists());
        assert!(db.released().is_empty());
    }

    #[tokio::test]
    async fn a_release_deletes_one_file_and_a_second_release_finds_none() {
        let version = checksum_of("old");
        let (store, _temp) = new_test_store(FakeDb::new(), serving("cur"));
        std::fs::create_dir_all(store.dir()).unwrap();
        let path = store.path(&version);
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, Permissions::from_mode(0o444)).unwrap();

        assert!(store.release_file(&version).await.unwrap());
        assert!(!path.exists());
        assert!(!store.release_file(&version).await.unwrap());
    }
}
