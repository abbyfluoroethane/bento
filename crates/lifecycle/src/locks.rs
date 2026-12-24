//! The action lock of one instance, shared by every process on the machine.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::OwnedMutexGuard;

/// How often a waiter asks for a lock file another process holds. Asking
/// again, rather than blocking, lets a cancelled waiter go at once.
const RETRY_EVERY: Duration = Duration::from_millis(100);

/// Holds the action lock of one instance in this process and, through a
/// lock file, against the others: `serve` and `sshd` both act on instances. The kernel frees the file lock of a process that dies.
///
/// The fields drop in order, so the file is free before the next action in
/// this process asks for it.
#[derive(Debug)]
pub(crate) struct InstanceGuard {
    _file: Option<FileLock>,
    _process: OwnedMutexGuard<()>,
}

impl InstanceGuard {
    /// Waits until no other process holds the lock file at `path`.
    pub(crate) async fn wait(process: OwnedMutexGuard<()>, path: &Path) -> io::Result<Self> {
        loop {
            match FileLock::attempt(path)? {
                Attempt::Held(file) => return Ok(Self::new(file, process)),
                Attempt::Busy => tokio::time::sleep(RETRY_EVERY).await,
            }
        }
    }

    /// Takes the lock file, or returns `None` when another process has it.
    pub(crate) fn attempt(process: OwnedMutexGuard<()>, path: &Path) -> io::Result<Option<Self>> {
        Ok(match FileLock::attempt(path)? {
            Attempt::Held(file) => Some(Self::new(file, process)),
            Attempt::Busy => None,
        })
    }

    fn new(file: Option<FileLock>, process: OwnedMutexGuard<()>) -> Self {
        Self {
            _file: file,
            _process: process,
        }
    }
}

enum Attempt {
    /// Ours. `None` when the volume had no room for a lock file.
    Held(Option<FileLock>),
    Busy,
}

/// An exclusive `flock` on a file that exists only while it is held.
#[derive(Debug)]
struct FileLock {
    path: PathBuf,
    /// Closing it releases the lock.
    _file: File,
}

impl FileLock {
    fn attempt(path: &Path) -> io::Result<Attempt> {
        loop {
            let file = match OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .open(path)
            {
                Ok(file) => file,
                // A full volume must not refuse the remove that frees it.
                // The copy this lock guards against cannot succeed there.
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
                    ) =>
                {
                    tracing::warn!(
                        path = %path.display(),
                        "no room for a lock file; locking in this process only"
                    );
                    return Ok(Attempt::Held(None));
                }
                Err(error) => return Err(error),
            };
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Ok(Attempt::Busy),
                Err(TryLockError::Error(error)) => return Err(error),
            }
            // The last holder may have removed the file between the open and
            // the lock. This lock is then on a file no one else will open.
            if is_at(&file, path)? {
                return Ok(Attempt::Held(Some(Self {
                    path: path.to_path_buf(),
                    _file: file,
                })));
            }
        }
    }
}

impl Drop for FileLock {
    /// Removes the file while it is still locked. Whoever opened it before
    /// sees in [`is_at`] that it is gone and starts over.
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            // A file left behind is harmless: the next holder reuses it.
            tracing::debug!(path = %self.path.display(), %error, "lock file not removed");
        }
    }
}

/// Whether `path` still names the open `file`.
fn is_at(file: &File, path: &Path) -> io::Result<bool> {
    let open = file.metadata()?;
    match std::fs::metadata(path) {
        Ok(named) => Ok((open.dev(), open.ino()) == (named.dev(), named.ino())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A guard as another process takes it: with a process lock of its own.
    async fn wait(path: &Path) -> InstanceGuard {
        InstanceGuard::wait(own_process_lock(), path).await.unwrap()
    }

    fn own_process_lock() -> OwnedMutexGuard<()> {
        Arc::new(tokio::sync::Mutex::new(()))
            .try_lock_owned()
            .unwrap()
    }

    #[tokio::test]
    async fn a_held_lock_is_busy_for_another_process_and_leaves_no_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("a.lock");
        let held = wait(&path).await;
        assert!(
            InstanceGuard::attempt(own_process_lock(), &path)
                .unwrap()
                .is_none()
        );
        drop(held);
        assert!(!path.exists());
        assert!(
            InstanceGuard::attempt(own_process_lock(), &path)
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_file_that_a_dead_process_left_does_not_block() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("a.lock");
        std::fs::write(&path, b"").unwrap();
        drop(wait(&path).await);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_missing_directory_is_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("not-mounted").join("a.lock");
        assert!(
            InstanceGuard::wait(own_process_lock(), &path)
                .await
                .is_err()
        );
    }

    #[test]
    fn only_one_holder_at_a_time_while_the_file_comes_and_goes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("a.lock");
        let holders = AtomicUsize::new(0);
        let turns = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        let held = loop {
                            match FileLock::attempt(&path).unwrap() {
                                Attempt::Held(held) => break held,
                                Attempt::Busy => std::thread::yield_now(),
                            }
                        };
                        assert_eq!(holders.fetch_add(1, Ordering::SeqCst), 0);
                        std::thread::yield_now();
                        holders.fetch_sub(1, Ordering::SeqCst);
                        turns.fetch_add(1, Ordering::SeqCst);
                        drop(held);
                    }
                });
            }
        });
        assert_eq!(turns.load(Ordering::SeqCst), 800);
    }
}
