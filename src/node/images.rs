//! Base images and VM disks. An image is stored under its checksum and never
//! changes, because it is the backing file of every VM disk built from it.

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::Mutex;

use super::command_output;
use crate::error::{Context, Result, bail};
use crate::types::{Checksum, ImageSource, VmId};

const PARTIAL: &str = "download-";

pub struct Images {
    images: PathBuf,
    disks: PathBuf,
    /// Held while a file becomes used or unused, so that a sweep cannot
    /// delete an image between the check and the disk that needs it.
    files: Mutex<()>,
}

/// An image the controller wants, and the version it knows this machine has.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WantedImage {
    pub name: String,
    pub source: ImageSource,
    pub have: Option<Checksum>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldImage {
    pub checksum: Checksum,
    pub size: u64,
    pub virtual_size: u64,
}

impl Images {
    pub fn new(images: &Path, disks: &Path) -> Result<Self> {
        for directory in [images, disks] {
            std::fs::create_dir_all(directory)
                .with_context(|| format!("create {}", directory.display()))?;
        }
        for file in std::fs::read_dir(images)?.flatten() {
            if file.file_name().to_string_lossy().starts_with(PARTIAL) {
                std::fs::remove_file(file.path())?;
            }
        }
        Ok(Self { images: images.into(), disks: disks.into(), files: Mutex::new(()) })
    }

    pub fn disk(&self, id: VmId) -> PathBuf {
        self.disks.join(format!("{id}.qcow2"))
    }
    pub fn seed(&self, id: VmId) -> PathBuf {
        self.disks.join(format!("{id}-seed.iso"))
    }

    /// Returns a valid local image matching `have` or a `pinned` checksum.
    pub fn cached(&self, wanted: &WantedImage) -> Option<HeldImage> {
        wanted
            .have
            .iter()
            .chain(&wanted.source.pinned)
            .find_map(|checksum| self.inspect(checksum.clone()).ok())
    }

    /// Returns the version this machine has, or downloads what the URL serves
    /// now.
    pub async fn ensure(&self, http: &reqwest::Client, wanted: &WantedImage) -> Result<HeldImage> {
        if let Some(held) = self.cached(wanted) {
            return Ok(held);
        }
        let url = &wanted.source.url;
        let partial = self.images.join(format!("{PARTIAL}{}", VmId::random()));
        let fetched = self.download(http, url, &partial, wanted.source.pinned.as_ref()).await;
        if fetched.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        self.inspect(fetched.with_context(|| format!("fetch {url}"))?)
    }

    async fn download(
        &self,
        http: &reqwest::Client,
        url: &str,
        partial: &Path,
        pinned: Option<&Checksum>,
    ) -> Result<Checksum> {
        tracing::info!(url, "downloading an image");
        let mut body = http.get(url).send().await?.error_for_status()?.bytes_stream();
        let file = tokio::fs::File::create(partial).await?;
        let mut writer = BufWriter::with_capacity(1 << 20, file);
        let mut hash = Sha256::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            hash.update(&chunk);
            writer.write_all(&chunk).await?;
        }
        writer.flush().await?;
        writer.into_inner().sync_all().await?;
        let checksum = Checksum::of(hash.finalize());
        if let Some(pinned) = pinned.filter(|pinned| **pinned != checksum) {
            bail!("the checksum is {checksum}, the configuration pins {pinned}");
        }
        read_header(partial).context("this is not a qcow2 image")?.check_base()?;
        let _files = self.files.lock().await;
        std::fs::set_permissions(partial, std::fs::Permissions::from_mode(0o444))?;
        std::fs::rename(partial, self.images.join(checksum.file_name()))?;
        Ok(checksum)
    }

    fn inspect(&self, checksum: Checksum) -> Result<HeldImage> {
        let path = self.images.join(checksum.file_name());
        let size = std::fs::metadata(&path)?.len();
        let header = read_header(&path)?;
        header.check_base()?;
        Ok(HeldImage { checksum, size, virtual_size: header.virtual_size })
    }

    /// Deletes every image that is not in `keep` and backs no disk here.
    pub async fn sweep(&self, keep: &[Checksum]) -> Result<()> {
        let _files = self.files.lock().await;
        let mut used: HashSet<String> = keep.iter().map(Checksum::file_name).collect();
        for disk in std::fs::read_dir(&self.disks)?.flatten() {
            if disk.path().extension().is_some_and(|extension| extension == "qcow2") {
                let header = read_header(&disk.path())
                    .with_context(|| format!("read {}", disk.path().display()))?;
                used.extend(header.backing);
            }
        }
        for image in std::fs::read_dir(&self.images)?.flatten() {
            let name = image.file_name().to_string_lossy().into_owned();
            if name.starts_with("sha256-") && !used.contains(&name) {
                std::fs::remove_file(image.path())?;
                tracing::info!(image = name, "deleted an unused image");
            }
        }
        Ok(())
    }

    /// Creates a disk that starts as the image and stores only changes.
    pub async fn create_disk(&self, id: VmId, base: &Checksum, gib: u64) -> Result<()> {
        let _files = self.files.lock().await;
        let (base, disk) = (self.images.join(base.file_name()), self.disk(id));
        let (base, disk, size) =
            (base.to_string_lossy(), disk.to_string_lossy(), format!("{gib}G"));
        let args = ["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b", &base, &disk, &size];
        command_output("qemu-img", &args, "").await.map(drop)
    }

    /// Copies the disk of a stopped VM. The copy keeps the same base image.
    pub async fn copy_disk(&self, id: VmId, source: VmId, gib: u64) -> Result<()> {
        let (from, to) = (self.disk(source), self.disk(id));
        let args = ["--reflink=auto", &from.to_string_lossy(), &to.to_string_lossy()];
        command_output("cp", &args, "").await?;
        self.grow_disk(id, gib).await
    }

    pub async fn grow_disk(&self, id: VmId, gib: u64) -> Result<()> {
        let disk = self.disk(id);
        if read_header(&disk)?.virtual_size >= gib << 30 {
            return Ok(());
        }
        let args = ["resize", "-q", &disk.to_string_lossy(), &format!("{gib}G")];
        command_output("qemu-img", &args, "").await.map(drop)
    }

    pub fn delete_files(&self, id: VmId) -> Result<()> {
        for path in [self.disk(id), self.seed(id)] {
            match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error).with_context(|| format!("delete {}", path.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

const QCOW2_INCOMPAT_DATA_FILE: u64 = 1 << 2;

struct Header {
    virtual_size: u64,
    /// Set by an offset or a length, so a name need not be readable.
    has_backing: bool,
    /// The file name of the backing image.
    backing: Option<String>,
    external_data_file: bool,
}

impl Header {
    fn check_base(&self) -> Result<()> {
        if self.has_backing {
            bail!("a base image cannot have a backing file");
        }
        if self.external_data_file {
            bail!("a base image cannot use an external data file");
        }
        Ok(())
    }
}

/// Reads the qcow2 header: magic, version, backing file offset and length,
/// virtual size, and (for version 3) incompatible feature flags.
fn read_header(path: &Path) -> Result<Header> {
    let mut file = std::fs::File::open(path)?;
    let mut header = [0; 32];
    file.read_exact(&mut header)?;
    if &header[..4] != b"QFI\xfb" {
        bail!("no qcow2 header");
    }
    let version = u32::from_be_bytes(header[4..8].try_into()?);
    if !matches!(version, 2 | 3) {
        bail!("unsupported qcow2 version {version}");
    }
    let offset = u64::from_be_bytes(header[8..16].try_into()?);
    let length = u32::from_be_bytes(header[16..20].try_into()?);
    let virtual_size = u64::from_be_bytes(header[24..32].try_into()?);
    let mut incompat = [0; 8];
    if version == 3 {
        file.seek(SeekFrom::Start(72))?;
        file.read_exact(&mut incompat)?;
    }
    let external_data_file = u64::from_be_bytes(incompat) & QCOW2_INCOMPAT_DATA_FILE != 0;
    let mut backing = None;
    if offset != 0 {
        if length > 1023 {
            bail!("a backing file name of {length} bytes");
        }
        let mut name = vec![0; length as usize];
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut name)?;
        let name = String::from_utf8_lossy(&name).into_owned();
        backing = Path::new(&name).file_name().map(|name| name.to_string_lossy().into_owned());
    }
    let has_backing = offset != 0 || length != 0;
    Ok(Header { virtual_size, has_backing, backing, external_data_file })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Arch;

    /// A qcow2 v3 header with an optional backing file and incompatible flags.
    fn qcow2_with_incompat(gib: u64, backing: &str, incompat: u64) -> Vec<u8> {
        let mut file = vec![0_u8; 104];
        file[0..8].copy_from_slice(b"QFI\xfb\0\0\0\x03");
        let offset: u64 = if backing.is_empty() { 0 } else { 104 };
        file[8..16].copy_from_slice(&offset.to_be_bytes());
        file[16..20].copy_from_slice(&(backing.len() as u32).to_be_bytes());
        file[20..24].copy_from_slice(&16_u32.to_be_bytes());
        file[24..32].copy_from_slice(&(gib << 30).to_be_bytes());
        file[72..80].copy_from_slice(&incompat.to_be_bytes());
        file[100..104].copy_from_slice(&104_u32.to_be_bytes());
        file.extend(backing.as_bytes());
        file
    }

    fn qcow2(gib: u64, backing: &str) -> Vec<u8> {
        qcow2_with_incompat(gib, backing, 0)
    }

    #[tokio::test]
    async fn a_sweep_keeps_images_that_are_wanted_or_back_a_disk() {
        let root = tempfile::tempdir().unwrap();
        let (dir, disks) = (root.path().join("images"), root.path().join("disks"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("download-old"), "").unwrap();
        let images = Images::new(&dir, &disks).unwrap();
        assert!(!dir.join("download-old").exists());

        let checksum = |digit: &str| -> Checksum { digit.repeat(64).parse().unwrap() };
        let path = |digit| dir.join(checksum(digit).file_name());
        for digit in ["a", "b", "c"] {
            std::fs::write(path(digit), qcow2(3, "")).unwrap();
        }
        let base = path("b").to_string_lossy().into_owned();
        std::fs::write(images.disk(VmId::random()), qcow2(20, &base)).unwrap();
        images.sweep(&[checksum("a")]).await.unwrap();
        assert!(path("a").exists() && path("b").exists() && !path("c").exists());

        // A disk that cannot be read may use any image, so nothing goes.
        std::fs::write(images.disk(VmId::random()), "short").unwrap();
        assert!(images.sweep(&[]).await.is_err() && path("a").exists());
    }

    #[test]
    fn inspect_rejects_backing_and_external_data_files_and_reuses_pinned() {
        let root = tempfile::tempdir().unwrap();
        let (dir, disks) = (root.path().join("images"), root.path().join("disks"));
        let images = Images::new(&dir, &disks).unwrap();
        let checksum = |digit: &str| -> Checksum { digit.repeat(64).parse().unwrap() };

        let write = |digit: &str, bytes: Vec<u8>| {
            std::fs::write(dir.join(checksum(digit).file_name()), bytes).unwrap();
        };
        write("a", qcow2(3, ""));
        write("b", qcow2(3, "/etc/passwd"));
        write("c", qcow2_with_incompat(3, "", QCOW2_INCOMPAT_DATA_FILE));
        write("d", qcow2_with_incompat(3, "", 1 << 4));

        assert!(images.inspect(checksum("a")).is_ok());
        assert!(images.inspect(checksum("b")).is_err());
        assert!(images.inspect(checksum("c")).is_err());
        assert!(images.inspect(checksum("d")).is_ok());

        let wanted = WantedImage {
            name: "base".into(),
            source: ImageSource {
                arch: Arch::X86_64,
                url: "https://example.invalid/base.qcow2".into(),
                pinned: Some(checksum("a")),
            },
            have: None,
        };
        assert_eq!(images.cached(&wanted).unwrap().checksum, checksum("a"));
    }
}
