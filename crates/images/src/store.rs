use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use bento_types::{Arch, Checksum, Image, ImageVersion};
use reqwest::{Request, Response};
use tokio::sync::{Mutex, OwnedMutexGuard};

/// The flock file inside the image directory. It guards image version
/// creation and deletion across processes.
const LOCK_FILE_NAME: &str = ".lock";

/// A thread-safe dynamic error returned through an injection seam.
pub type DynError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Any failure from image fetching, storage, or overlay creation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{context}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("{context}")]
    Dependency {
        context: String,
        #[source]
        source: DynError,
    },
    #[error("no image named {0:?} is on the allowlist")]
    UnknownImage(String),
    #[error("image {image} has no {arch} source")]
    NoSource { image: String, arch: Arch },
    #[error("download {url}: the server answered {status}")]
    BadStatus { url: String, status: u16 },
    #[error("{url} is not a valid address")]
    BadUrl {
        url: String,
        #[source]
        source: DynError,
    },
    #[error("download {url}")]
    Download {
        url: String,
        #[source]
        source: DynError,
    },
    #[error("the download hashed to {downloaded} but the allowlist pins {pinned}")]
    PinMismatch {
        pinned: Checksum,
        downloaded: Checksum,
    },
    #[error("fetch {image}")]
    Fetch {
        image: String,
        #[source]
        source: Box<Error>,
    },
    #[error("overlay disk size must be positive")]
    EmptyOverlay,
    #[error("image version {checksum} is not in the store (expected {})", path.display())]
    MissingBacking { checksum: Checksum, path: PathBuf },
    #[error("image version {0} still backs a disk on this machine")]
    InUse(Checksum),
    #[error("a background task failed")]
    Task(#[source] tokio::task::JoinError),
    #[error("{context}: {output}")]
    Command {
        context: &'static str,
        #[source]
        source: DynError,
        output: String,
    },
    #[error("{0}")]
    Multiple(MultipleErrors),
}

/// The result type used throughout this crate.
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub struct MultipleErrors(Vec<Error>);

impl fmt::Display for MultipleErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, error) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_str("\n")?;
            }
            write!(f, "{error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for MultipleErrors {}

pub(crate) fn joined(mut errors: Vec<Error>) -> Result<()> {
    match errors.len() {
        0 => Ok(()),
        1 => Err(errors.pop().expect("length checked")),
        _ => Err(Error::Multiple(MultipleErrors(errors))),
    }
}

pub(crate) fn io_error(context: impl Into<String>, source: io::Error) -> Error {
    Error::Io {
        context: context.into(),
        source,
    }
}

pub(crate) fn dependency(context: impl Into<String>, source: DynError) -> Error {
    Error::Dependency {
        context: context.into(),
        source,
    }
}

/// Sends one HTTP request. [`ReqwestClient`] is the real implementation;
/// tests inject a fake so no network is touched.
#[async_trait]
pub trait Doer: Send + Sync {
    async fn do_request(&self, request: Request) -> std::result::Result<Response, DynError>;
}

/// The production HTTP request client.
#[derive(Debug, Clone)]
pub struct ReqwestClient(reqwest::Client);

impl ReqwestClient {
    pub fn new(client: reqwest::Client) -> Self {
        Self(client)
    }
}

impl Default for ReqwestClient {
    fn default() -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        Self(reqwest::Client::new())
    }
}

#[async_trait]
impl Doer for ReqwestClient {
    async fn do_request(&self, request: Request) -> std::result::Result<Response, DynError> {
        Ok(self.0.execute(request).await?)
    }
}

#[async_trait]
impl Doer for reqwest::Client {
    async fn do_request(&self, request: Request) -> std::result::Result<Response, DynError> {
        Ok(self.execute(request).await?)
    }
}

/// A command failure and all output produced before it failed.
#[derive(Debug)]
pub struct RunError {
    source: DynError,
    output: Vec<u8>,
}

impl RunError {
    pub fn new(source: impl Into<DynError>, output: impl Into<Vec<u8>>) -> Self {
        Self {
            source: source.into(),
            output: output.into(),
        }
    }

    pub fn output(&self) -> &[u8] {
        &self.output
    }

    pub(crate) fn into_parts(self) -> (DynError, Vec<u8>) {
        (self.source, self.output)
    }
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.source.fmt(f)
    }
}

impl std::error::Error for RunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Executes a host command such as qemu-img. Tests inject a fake so
/// nothing runs on the development machine.
#[async_trait]
pub trait Runner: Send + Sync {
    async fn run(&self, name: &str, args: &[OsString]) -> std::result::Result<Vec<u8>, RunError>;
}

/// The production host command runner.
#[derive(Debug, Clone, Copy, Default)]
pub struct CommandRunner;

#[async_trait]
impl Runner for CommandRunner {
    async fn run(&self, name: &str, args: &[OsString]) -> std::result::Result<Vec<u8>, RunError> {
        let stdout_file = tempfile::tempfile().map_err(|error| RunError::new(error, Vec::new()))?;
        let stderr_file = tempfile::tempfile().map_err(|error| RunError::new(error, Vec::new()))?;
        let stdout = stdout_file
            .try_clone()
            .map_err(|error| RunError::new(error, Vec::new()))?;
        let stderr = stderr_file
            .try_clone()
            .map_err(|error| RunError::new(error, Vec::new()))?;
        let status = tokio::process::Command::new(name)
            .args(args)
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .kill_on_drop(true)
            .status()
            .await
            .map_err(|error| RunError::new(error, Vec::new()))?;
        let stdout = read_command_output(stdout_file)
            .await
            .map_err(|error| RunError::new(error, Vec::new()))?;
        let stderr = read_command_output(stderr_file)
            .await
            .map_err(|error| RunError::new(error, Vec::new()))?;
        if status.success() {
            Ok(stdout)
        } else {
            let mut combined = stdout;
            if !combined.is_empty() && !combined.ends_with(b"\n") && !stderr.is_empty() {
                combined.push(b'\n');
            }
            combined.extend(stderr);
            Err(RunError::new(
                io::Error::other(format!("command exited with {status}")),
                combined,
            ))
        }
    }
}

async fn read_command_output(file: File) -> io::Result<Vec<u8>> {
    let mut file = tokio::fs::File::from_std(file);
    tokio::io::AsyncSeekExt::seek(&mut file, std::io::SeekFrom::Start(0)).await?;
    let mut output = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut file, &mut output).await?;
    Ok(output)
}

/// What the image store needs from the database about this machine. The
/// real store implements it for one host row.
#[async_trait]
pub trait DB: Send + Sync {
    /// The operator allowlist.
    async fn images(&self) -> std::result::Result<Vec<Image>, DynError>;
    /// The version this machine uses for new instances of an image.
    async fn current(
        &self,
        image_name: &str,
    ) -> std::result::Result<Option<ImageVersion>, DynError>;
    /// Records that this machine holds a version, and with `current`
    /// makes it the one new instances use.
    async fn record(
        &self,
        version: ImageVersion,
        current: bool,
    ) -> std::result::Result<(), DynError>;
    /// Versions this machine holds that are neither current nor the base
    /// of one of its instances.
    async fn unused(&self) -> std::result::Result<Vec<ImageVersion>, DynError>;
    /// Records that this machine deleted a version's file.
    async fn release(&self, checksum: &Checksum) -> std::result::Result<(), DynError>;
}

/// The database of a machine that has none. A runner never reads the
/// allowlist: it fetches what the controller names and makes overlays.
struct NoDatabase;

fn no_database<T>() -> std::result::Result<T, DynError> {
    Err(Box::new(io::Error::other(
        "this machine has no image database",
    )))
}

#[async_trait]
impl DB for NoDatabase {
    async fn images(&self) -> std::result::Result<Vec<Image>, DynError> {
        no_database()
    }
    async fn current(&self, _: &str) -> std::result::Result<Option<ImageVersion>, DynError> {
        no_database()
    }
    async fn record(&self, _: ImageVersion, _: bool) -> std::result::Result<(), DynError> {
        no_database()
    }
    async fn unused(&self) -> std::result::Result<Vec<ImageVersion>, DynError> {
        no_database()
    }
    async fn release(&self, _: &Checksum) -> std::result::Result<(), DynError> {
        no_database()
    }
}

#[async_trait]
impl<T: DB + ?Sized> DB for Arc<T> {
    async fn images(&self) -> std::result::Result<Vec<Image>, DynError> {
        (**self).images().await
    }
    async fn current(
        &self,
        image_name: &str,
    ) -> std::result::Result<Option<ImageVersion>, DynError> {
        (**self).current(image_name).await
    }
    async fn record(
        &self,
        version: ImageVersion,
        current: bool,
    ) -> std::result::Result<(), DynError> {
        (**self).record(version, current).await
    }
    async fn unused(&self) -> std::result::Result<Vec<ImageVersion>, DynError> {
        (**self).unused().await
    }
    async fn release(&self, checksum: &Checksum) -> std::result::Result<(), DynError> {
        (**self).release(checksum).await
    }
}

/// The content-addressed image store of one machine. One version lives at
/// `dir()/sha256-<hex>.qcow2`; the path never changes, and the path never
/// holds different content.
#[derive(Clone)]
pub struct Store {
    pub(crate) dir: PathBuf,
    pub(crate) db: Arc<dyn DB>,
    pub(crate) client: Arc<dyn Doer>,
    pub(crate) runner: Arc<dyn Runner>,
    pub(crate) qemu_img: OsString,
    /// Where this machine keeps its overlays, when the caller named it.
    pub(crate) overlay_dir: Option<PathBuf>,

    // Serializes version creation and deletion in this process; the flock
    // on LOCK_FILE_NAME does so across processes.
    lock: Arc<Mutex<()>>,
}

impl Store {
    /// Returns a store rooted at `dir`.
    pub fn new<D>(dir: impl Into<PathBuf>, db: D) -> Self
    where
        D: DB + 'static,
    {
        Self {
            dir: dir.into(),
            db: Arc::new(db),
            client: Arc::new(ReqwestClient::default()),
            runner: Arc::new(CommandRunner),
            qemu_img: OsString::from("qemu-img"),
            overlay_dir: None,
            lock: Arc::new(Mutex::new(())),
        }
    }

    /// Returns a store with no database: it fetches what it is told and
    /// makes overlays, which is all a runner needs.
    pub fn standalone(dir: impl Into<PathBuf>) -> Self {
        Self::new(dir, NoDatabase)
    }

    /// Sets the HTTP client used to download images.
    pub fn with_http_client<D: Doer + 'static>(mut self, client: D) -> Self {
        self.client = Arc::new(client);
        self
    }

    /// Sets the command runner used for qemu-img.
    pub fn with_runner<R: Runner + 'static>(mut self, runner: R) -> Self {
        self.runner = Arc::new(runner);
        self
    }

    /// Sets the qemu-img binary path.
    pub fn with_qemu_img(mut self, path: impl Into<OsString>) -> Self {
        self.qemu_img = path.into();
        self
    }

    /// Names the directory that holds this machine's overlays. A version
    /// that backs one of them is then never deleted, whatever the database
    /// says: a database restored from an older copy does not know every
    /// guest.
    pub fn with_overlay_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.overlay_dir = Some(dir.into());
        self
    }

    /// Returns the image directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The content-addressed path of a version in this directory.
    pub fn path(&self, checksum: &Checksum) -> PathBuf {
        self.dir.join(checksum.file_name())
    }

    /// Takes the in-process mutex and then an exclusive flock on the lock
    /// file in the image directory. The guard releases both when dropped.
    pub(crate) async fn acquire_lock(&self) -> Result<StoreLock> {
        let process_guard = Arc::clone(&self.lock).lock_owned().await;
        let dir = self.dir.clone();
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&dir)
                .map_err(|error| io_error("create image directory", error))?;
            let file = File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(dir.join(LOCK_FILE_NAME))
                .map_err(|error| io_error("open lock file", error))?;
            file.lock().map_err(|error| io_error("flock", error))?;
            Ok(StoreLock {
                _process_guard: process_guard,
                file,
            })
        })
        .await
        .map_err(Error::Task)?
    }
}

pub(crate) struct StoreLock {
    _process_guard: OwnedMutexGuard<()>,
    file: File,
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::FakeDb;

    #[test]
    fn a_version_lives_at_its_content_address() {
        let checksum = Checksum::filled(0xab);
        let store = Store::new("/var/lib/bento/images", FakeDb::new());
        assert_eq!(
            store.path(&checksum),
            PathBuf::from(format!(
                "/var/lib/bento/images/sha256-{}.qcow2",
                "ab".repeat(32)
            ))
        );
    }

    #[tokio::test]
    async fn command_runner_separates_success_stderr_and_preserves_failure_output() {
        let runner = CommandRunner;
        let output = runner
            .run(
                "/bin/sh",
                &[
                    OsString::from("-c"),
                    OsString::from("printf out; printf warning >&2"),
                ],
            )
            .await
            .expect("successful command");
        assert_eq!(output, b"out");

        let error = runner
            .run(
                "/bin/sh",
                &[
                    OsString::from("-c"),
                    OsString::from("printf out; printf error >&2; exit 7"),
                ],
            )
            .await
            .expect_err("failed command");
        assert_eq!(error.output(), b"out\nerror");
    }
}
