use std::ffi::{OsStr, OsString};
use std::io::{self, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use tempfile::TempDir;
use tokio::io::AsyncReadExt as _;
use tokio::net::UnixStream;
use tokio::process::Command;

use crate::Seed;
use crate::seed::SeedError;

/// A host command failed to run or exited unsuccessfully.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("run command")]
    Io(#[from] io::Error),
    /// `output` is stdout and stderr interleaved.
    #[error("{status}: {}", String::from_utf8_lossy(output).trim_end())]
    Failed { status: String, output: Vec<u8> },
}

/// Anything that stops a seed from being rendered, built, or deleted.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid seed")]
    Seed(#[from] SeedError),
    #[error("seed ISO path {} has no file name", .0.display())]
    NoFileName(PathBuf),
    #[error("create staging directory")]
    CreateStaging(#[source] io::Error),
    #[error("write {name}")]
    Write {
        name: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("xorriso failed")]
    Xorriso(#[source] CommandError),
    #[error("delete seed ISO {}", path.display())]
    Delete {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Runs a host command such as `xorriso`; tests substitute a fake.
#[async_trait]
pub trait Runner: Send + Sync {
    async fn run(&self, name: &OsStr, args: &[OsString]) -> Result<Vec<u8>, CommandError>;
}

#[derive(Debug)]
struct ExecRunner;

#[async_trait]
impl Runner for ExecRunner {
    async fn run(&self, name: &OsStr, args: &[OsString]) -> Result<Vec<u8>, CommandError> {
        // One socket for both streams keeps stdout and stderr in order.
        let (reader, writer) = StdUnixStream::pair()?;
        let stderr = writer.try_clone()?;
        reader.set_nonblocking(true)?;
        let mut reader = UnixStream::from_std(reader)?;
        let mut child = Command::new(name)
            .args(args)
            .kill_on_drop(true)
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .stderr(Stdio::from(OwnedFd::from(stderr)))
            .spawn()?;
        let mut output = Vec::new();
        let (read, status) = tokio::join!(reader.read_to_end(&mut output), child.wait());
        read?;
        let status = status?;
        if status.success() {
            return Ok(output);
        }
        let status = status
            .code()
            .map_or_else(|| status.to_string(), |code| format!("exit status {code}"));
        Err(CommandError::Failed { status, output })
    }
}

/// Builds NoCloud seed ISOs with `xorriso`.
pub struct Builder {
    pub runner: Arc<dyn Runner>,
    pub xorriso: PathBuf,
}

impl Default for Builder {
    fn default() -> Self {
        Self {
            runner: Arc::new(ExecRunner),
            xorriso: PathBuf::from("xorriso"),
        }
    }
}

impl Builder {
    /// Writes the NoCloud ISO at `iso_path`. The volume label `cidata` is
    /// what makes cloud-init take the disk as a seed. The ISO holds the
    /// owner's public keys; the caller detaches it and calls [`delete`]
    /// after the first successful boot (SPEC 6.3).
    pub async fn build(&self, seed: &Seed, iso_path: impl AsRef<Path>) -> Result<(), Error> {
        let iso_path = iso_path.as_ref();
        let files = seed.render()?;

        let staging = tempfile::Builder::new()
            .prefix("bento-seed-")
            .tempdir()
            .map_err(Error::CreateStaging)?;
        write_seed_file(&staging, "meta-data", &files.meta_data)?;
        write_seed_file(&staging, "user-data", &files.user_data)?;
        write_seed_file(&staging, "network-config", &files.network_config)?;

        let partial = PartialFile::create(iso_path)?;
        let args = [
            OsStr::new("-as"),
            OsStr::new("mkisofs"),
            OsStr::new("-output"),
            partial.path.as_os_str(),
            OsStr::new("-volid"),
            OsStr::new("cidata"),
            OsStr::new("-joliet"),
            OsStr::new("-rational-rock"),
            staging.path().as_os_str(),
        ]
        .map(OsString::from);
        self.runner
            .run(self.xorriso.as_os_str(), &args)
            .await
            .map_err(Error::Xorriso)?;
        partial.commit(iso_path)
    }
}

/// The ISO under construction, `<final name>.partial`. The lifecycle
/// treats "the ISO exists" as "the seed is complete" (SPEC 6.3), so the
/// final path only ever appears through [`PartialFile::commit`]. Dropping
/// the file without committing (error, cancelled future) removes it.
struct PartialFile {
    path: PathBuf,
    committed: bool,
}

impl PartialFile {
    /// Claims the partial name for `iso_path`, clearing one left by a crash.
    fn create(iso_path: &Path) -> Result<Self, Error> {
        let mut name = iso_path
            .file_name()
            .ok_or_else(|| Error::NoFileName(iso_path.to_owned()))?
            .to_owned();
        name.push(".partial");
        let path = iso_path.with_file_name(name);
        remove_if_present(&path)?;
        Ok(Self {
            path,
            committed: false,
        })
    }

    fn commit(mut self, iso_path: &Path) -> Result<(), Error> {
        std::fs::rename(&self.path, iso_path).map_err(|source| Error::Write {
            name: "seed ISO",
            source,
        })?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for PartialFile {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn write_seed_file(staging: &TempDir, name: &'static str, contents: &str) -> Result<(), Error> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(staging.path().join(name))
        .and_then(|mut file| file.write_all(contents.as_bytes()))
        .map_err(|source| Error::Write { name, source })
}

fn remove_if_present(path: &Path) -> Result<(), Error> {
    match std::fs::remove_file(path) {
        Err(source) if source.kind() != io::ErrorKind::NotFound => Err(Error::Delete {
            path: path.to_owned(),
            source,
        }),
        _ => Ok(()),
    }
}

/// Removes a seed ISO; one already gone counts as removed.
pub fn delete(iso_path: impl AsRef<Path>) -> Result<(), Error> {
    remove_if_present(iso_path.as_ref())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::seed::SeedError;
    use crate::seed::tests::test_seed;

    #[derive(Debug, Default)]
    struct FakeState {
        calls: Vec<Vec<OsString>>,
        staged: HashMap<String, String>,
    }

    /// Captures the xorriso invocation and snapshots the staging
    /// directory contents at call time, before `Builder::build` removes
    /// it.
    #[derive(Debug, Clone, Default)]
    struct FakeRunner {
        state: Arc<Mutex<FakeState>>,
        fail: bool,
        hang: bool,
    }

    #[async_trait]
    impl Runner for FakeRunner {
        async fn run(&self, name: &OsStr, args: &[OsString]) -> Result<Vec<u8>, CommandError> {
            {
                let mut state = self.state.lock().unwrap();
                let mut call = vec![name.to_owned()];
                call.extend_from_slice(args);
                state.calls.push(call);
                if let Some(directory) = args.last() {
                    state.staged.clear();
                    if let Ok(entries) = std::fs::read_dir(directory) {
                        for entry in entries.flatten() {
                            if let Ok(contents) = std::fs::read_to_string(entry.path()) {
                                state.staged.insert(
                                    entry.file_name().to_string_lossy().into_owned(),
                                    contents,
                                );
                            }
                        }
                    }
                }
            }
            // Like xorriso, write the output file before the command ends.
            if let Some(position) = args.iter().position(|arg| arg == "-output") {
                std::fs::write(&args[position + 1], b"iso").unwrap();
            }
            if self.hang {
                std::future::pending::<()>().await;
            }
            if self.fail {
                return Err(CommandError::Failed {
                    status: "exit status 1".into(),
                    output: b"xorriso says no".to_vec(),
                });
            }
            Ok(Vec::new())
        }
    }

    fn builder(runner: FakeRunner) -> Builder {
        Builder {
            runner: Arc::new(runner),
            xorriso: PathBuf::from("xorriso"),
        }
    }

    fn golden(name: &str) -> String {
        std::fs::read_to_string(format!("{}/testdata/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    #[tokio::test]
    async fn build_writes_staged_files_and_renames_the_partial() {
        let runner = FakeRunner::default();
        let state = Arc::clone(&runner.state);
        let builder = builder(runner);
        let temp = tempfile::tempdir().unwrap();
        let iso_path = temp.path().join("seed.iso");

        builder.build(&test_seed(), &iso_path).await.unwrap();

        let state = state.lock().unwrap();
        assert_eq!(state.calls.len(), 1);
        let call = &state.calls[0];
        assert_eq!(call[0], "xorriso");
        let args = call[1..]
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        for expected in [
            "-as mkisofs".to_string(),
            format!("-output {}.partial", iso_path.display()),
            "-volid cidata".to_string(),
        ] {
            assert!(
                args.contains(&expected),
                "xorriso args missing {expected:?}: {args}"
            );
        }
        for name in ["meta-data", "user-data", "network-config"] {
            assert_eq!(
                state.staged.get(name),
                Some(&golden(&format!("{name}.golden")))
            );
        }

        assert_eq!(std::fs::read(&iso_path).unwrap(), b"iso");
        assert!(!temp.path().join("seed.iso.partial").exists());

        let staging_directory = Path::new(state.calls[0].last().unwrap());
        assert!(
            !staging_directory.exists(),
            "staging directory must be removed"
        );
    }

    #[tokio::test]
    async fn an_invalid_seed_never_runs_xorriso() {
        let runner = FakeRunner::default();
        let state = Arc::clone(&runner.state);
        let builder = builder(runner);
        let mut seed = test_seed();
        seed.authorized_keys.clear();

        let result = builder.build(&seed, "seed.iso").await;
        assert!(matches!(result, Err(Error::Seed(SeedError::NoKeys))));
        assert!(state.lock().unwrap().calls.is_empty());
    }

    #[tokio::test]
    async fn a_failed_xorriso_leaves_no_file() {
        let runner = FakeRunner {
            fail: true,
            ..FakeRunner::default()
        };
        let state = Arc::clone(&runner.state);
        let mut builder = builder(runner);
        builder.xorriso = PathBuf::from("/opt/xorriso");
        let temp = tempfile::tempdir().unwrap();

        let error = builder
            .build(&test_seed(), temp.path().join("seed.iso"))
            .await
            .expect_err("build succeeded");
        assert!(matches!(&error, Error::Xorriso(_)));
        let cause = std::error::Error::source(&error).unwrap();
        assert!(cause.to_string().contains("xorriso says no"), "{cause}");
        assert_eq!(state.lock().unwrap().calls[0][0], "/opt/xorriso");
        // The fake wrote output before it failed; none may remain.
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_cancelled_build_leaves_no_file() {
        let runner = FakeRunner {
            hang: true,
            ..FakeRunner::default()
        };
        let builder = builder(runner);
        let temp = tempfile::tempdir().unwrap();
        let iso_path = temp.path().join("seed.iso");

        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            builder.build(&test_seed(), &iso_path),
        )
        .await
        .unwrap_err();

        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_failed_rebuild_keeps_the_previous_iso() {
        let runner = FakeRunner {
            fail: true,
            ..FakeRunner::default()
        };
        let builder = builder(runner);
        let temp = tempfile::tempdir().unwrap();
        let iso_path = temp.path().join("seed.iso");
        std::fs::write(&iso_path, b"old").unwrap();

        builder.build(&test_seed(), &iso_path).await.unwrap_err();

        assert_eq!(std::fs::read(&iso_path).unwrap(), b"old");
    }

    #[tokio::test]
    async fn a_stale_partial_file_is_replaced() {
        let builder = builder(FakeRunner::default());
        let temp = tempfile::tempdir().unwrap();
        let iso_path = temp.path().join("seed.iso");
        std::fs::write(temp.path().join("seed.iso.partial"), b"crashed").unwrap();

        builder.build(&test_seed(), &iso_path).await.unwrap();

        assert_eq!(std::fs::read(&iso_path).unwrap(), b"iso");
        assert!(!temp.path().join("seed.iso.partial").exists());
    }

    #[tokio::test]
    async fn a_path_without_a_file_name_is_refused() {
        let builder = builder(FakeRunner::default());
        let error = builder.build(&test_seed(), "/").await.unwrap_err();
        assert!(matches!(error, Error::NoFileName(_)), "{error:?}");
    }

    #[test]
    fn delete_ignores_a_missing_iso() {
        let temp = tempfile::tempdir().unwrap();
        let iso = temp.path().join("seed.iso");
        std::fs::write(&iso, b"iso").unwrap();
        delete(&iso).unwrap();
        assert!(!iso.exists());
        delete(&iso).unwrap();
    }
}
