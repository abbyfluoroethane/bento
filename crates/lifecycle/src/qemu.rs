use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use thiserror::Error as ThisError;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;

use crate::{OverlayResizer, SeamError};

/// A command failure and all output produced before it failed.
#[derive(Debug, ThisError)]
#[error("command failed")]
pub struct RunError {
    #[source]
    source: io::Error,
    output: Vec<u8>,
}

impl RunError {
    pub fn new(source: io::Error, output: impl Into<Vec<u8>>) -> Self {
        Self {
            source,
            output: output.into(),
        }
    }

    pub fn output(&self) -> &[u8] {
        &self.output
    }
}

/// Why `qemu-img resize` failed.
#[derive(Debug, ThisError)]
pub enum ResizeError {
    #[error("cannot resize {} to {gib} GiB: the size is not positive", path.display())]
    NotPositive { path: PathBuf, gib: u64 },
    #[error("qemu-img resize of {} to {gib} GiB failed: {output}", path.display())]
    Command {
        path: PathBuf,
        gib: u64,
        output: String,
        #[source]
        source: RunError,
    },
}

/// Executes a host command such as `qemu-img`. Tests use a fake so no
/// process runs on a development host.
#[async_trait]
pub trait CommandRunner: Send + Sync {
    async fn run(&self, name: &OsStr, args: &[OsString]) -> Result<Vec<u8>, RunError>;
}

#[derive(Debug)]
struct ExecRunner;

#[async_trait]
impl CommandRunner for ExecRunner {
    async fn run(&self, name: &OsStr, args: &[OsString]) -> Result<Vec<u8>, RunError> {
        let mut child = Command::new(name)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| RunError::new(error, Vec::new()))?;
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let mut output = Vec::new();
        let mut err_output = Vec::new();
        let (read_out, read_err, status) = tokio::join!(
            stdout.read_to_end(&mut output),
            stderr.read_to_end(&mut err_output),
            child.wait()
        );
        output.extend(err_output);
        read_out.map_err(|error| RunError::new(error, output.clone()))?;
        read_err.map_err(|error| RunError::new(error, output.clone()))?;
        let status = status.map_err(|error| RunError::new(error, output.clone()))?;
        if status.success() {
            Ok(output)
        } else {
            Err(RunError::new(io::Error::other(status.to_string()), output))
        }
    }
}

/// Grows qcow2 overlays with `qemu-img resize` (SPEC 14.2).
pub struct QemuImgResizer {
    pub runner: Arc<dyn CommandRunner>,
    pub qemu_img: PathBuf,
}

impl Default for QemuImgResizer {
    fn default() -> Self {
        Self {
            runner: Arc::new(ExecRunner),
            qemu_img: PathBuf::from("qemu-img"),
        }
    }
}

#[async_trait]
impl OverlayResizer for QemuImgResizer {
    async fn resize_overlay(&self, overlay_path: &Path, disk_gib: u64) -> Result<(), SeamError> {
        if disk_gib == 0 {
            return Err(Box::new(ResizeError::NotPositive {
                path: overlay_path.to_owned(),
                gib: disk_gib,
            }));
        }
        let args = [
            OsString::from("resize"),
            overlay_path.as_os_str().to_owned(),
            OsString::from(format!("{disk_gib}G")),
        ];
        match self.runner.run(self.qemu_img.as_os_str(), &args).await {
            Ok(_) => Ok(()),
            Err(source) => Err(Box::new(ResizeError::Command {
                path: overlay_path.to_owned(),
                gib: disk_gib,
                output: String::from_utf8_lossy(source.output()).into_owned(),
                source,
            })),
        }
    }
}
