use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};

use crate::{Clock, Error, Result, Store, migrate, path_text};

impl Store {
    /// Writes a consistent snapshot with SQLite's online backup API; a raw file copy is unsafe under WAL. The destination must not
    /// exist.
    pub async fn dump_db(&self, destination: impl AsRef<Path>) -> Result<()> {
        let destination = destination.as_ref().to_path_buf();
        self.with_conn(move |source| dump_into(source, &destination))
            .await
    }
}

fn dump_into(source: &Connection, destination: &Path) -> Result<()> {
    let display = path_text(destination);
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
    {
        Ok(file) => drop(file),
        Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(Error::DumpDestinationExists { path: display });
        }
        Err(source) => {
            return Err(Error::DumpDestination {
                path: display,
                source,
            });
        }
    }

    let mut target = Connection::open(destination)?;
    let backup = Backup::new(source, &mut target)?;
    backup.run_to_completion(128, Duration::from_millis(1), None)?;
    Ok(())
}

/// How far a restore raises the controller epoch when the epoch of the
/// replaced database cannot be read. Every `serve` start raises it by one,
/// and a runner refuses an epoch below the highest it accepted,
/// so this is more starts than can lie between a backup and its restore.
const UNKNOWN_EPOCH_MARGIN: i64 = 1_000_000;

/// What a restore did with the database it replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Replaced {
    /// It was readable. A consistent copy is at the path the caller gave.
    Copied,
    /// It was damaged. Its files moved, as they were, to the path the
    /// caller gave.
    MovedAside,
    /// There was none.
    Missing,
}

/// Replaces the database at `live` with the one at `source`,
/// and keeps what it replaces at `aside`.
///
/// It does not open `live` as a [`Store`], so it works on the two databases
/// a restore exists for: one that a newer build has migrated, which
/// [`Store::open`] refuses, and one that is damaged. The units must be
/// stopped.
///
/// The copy is prepared and checked first, as in [`Store::restore_db`]. A
/// failure before the swap leaves `live` as it was.
pub async fn restore_file(
    live: impl AsRef<Path>,
    source: impl AsRef<Path>,
    aside: impl AsRef<Path>,
) -> Result<Replaced> {
    let live = live.as_ref().to_path_buf();
    let source = source.as_ref().to_path_buf();
    let aside = aside.as_ref().to_path_buf();
    tokio::task::spawn_blocking(move || restore_over(&live, &source, &aside, &Clock::System))
        .await?
}

fn restore_over(live: &Path, source: &Path, aside: &Path, clock: &Clock) -> Result<Replaced> {
    // The move below would replace it.
    if aside.exists() {
        return Err(Error::DumpDestinationExists {
            path: path_text(aside),
        });
    }
    let exists = live.try_exists().map_err(|error| Error::ReplaceLive {
        path: path_text(live),
        source: error,
    })?;
    if exists {
        match restore_in_place(live, source, aside, clock) {
            Ok(()) => return Ok(Replaced::Copied),
            Err(InPlace::Damaged) => {}
            Err(InPlace::Failed(error)) => return Err(error),
        }
    }

    let from = open_source(source)?;
    let temporary = TemporaryDatabase::create(live)?;
    let prepared = prepare_copy(&from, &temporary.path, Fences::Unknown, clock)
        .map_err(|error| Error::RestoreNotApplied(Box::new(error)))?;
    drop(from);
    // One file with no WAL beside it, so a rename moves all of it.
    prepared.pragma_update(None, "journal_mode", "DELETE")?;
    prepared
        .close()
        .map_err(|(_, error)| Error::Sqlite(error))?;

    let replace = |error| Error::ReplaceLive {
        path: path_text(live),
        source: error,
    };
    if exists {
        // The new file gets the mode of the one it replaces.
        let mode = std::fs::metadata(live).map_err(replace)?.permissions();
        std::fs::set_permissions(&temporary.path, mode).map_err(replace)?;
    }
    std::fs::File::open(&temporary.path)
        .and_then(|file| file.sync_all())
        .map_err(replace)?;
    // The WAL files go too, also when the main file is gone: SQLite would
    // replay an old WAL into the new file.
    for suffix in ["-wal", "-shm", ""] {
        match std::fs::rename(with_suffix(live, suffix), with_suffix(aside, suffix)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(replace(error)),
        }
    }
    std::fs::rename(&temporary.path, live).map_err(replace)?;
    if let Some(parent) = live
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(replace)?;
    }
    Ok(if exists {
        Replaced::MovedAside
    } else {
        Replaced::Missing
    })
}

/// Why a restore could not go through the open live database.
enum InPlace {
    /// SQLite cannot read it.
    Damaged,
    Failed(Error),
}

impl From<Error> for InPlace {
    fn from(error: Error) -> Self {
        use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
        match error {
            Error::Sqlite(rusqlite::Error::SqliteFailure(failure, _))
                if matches!(failure.code, DatabaseCorrupt | NotADatabase) =>
            {
                Self::Damaged
            }
            error => Self::Failed(error),
        }
    }
}

/// The usual restore: a copy of the live database goes to `aside`, and the
/// prepared copy goes into the live file in one transaction.
fn restore_in_place(
    live: &Path,
    source: &Path,
    aside: &Path,
    clock: &Clock,
) -> std::result::Result<(), InPlace> {
    // The source errors come first. A damaged source must read as a failure,
    // not as a damaged live database.
    let from = open_source(source).map_err(InPlace::Failed)?;
    // A plain connection: no baseline, no migration, no version check.
    let mut target = Connection::open_with_flags(live, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(Error::Sqlite)?;
    target
        .busy_timeout(Duration::from_millis(5000))
        .map_err(Error::Sqlite)?;
    let (epoch, generations) = read_fences(&target)?;
    if let Err(error) = dump_into(&target, aside) {
        // A half-written copy would stand in the way of the move.
        if !matches!(error, Error::DumpDestinationExists { .. }) {
            let _ = std::fs::remove_file(aside);
        }
        return Err(error.into());
    }
    let temporary = TemporaryDatabase::create(live).map_err(InPlace::Failed)?;
    let prepared = prepare_copy(
        &from,
        &temporary.path,
        Fences::Known { epoch, generations },
        clock,
    )
    .map_err(|error| InPlace::Failed(Error::RestoreNotApplied(Box::new(error))))?;
    if let Err(error) = replace_pages(&prepared, &mut target) {
        let error = InPlace::from(error);
        if matches!(error, InPlace::Damaged) {
            // The move puts the damaged file itself here.
            let _ = std::fs::remove_file(aside);
        }
        return Err(error);
    }
    Ok(())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

impl Store {
    /// Replaces this database with the one at `source`, brought up to the
    /// current schema.
    ///
    /// The work happens on a temporary copy beside the live database:
    ///
    /// 1. copy `source` to it;
    /// 2. run the baseline and every migration, and apply the epoch and
    ///    generation rules;
    /// 3. check it (`integrity_check`, `foreign_key_check`);
    /// 4. only then copy its pages into the live connection.
    ///
    /// A failure in steps 1 to 3 returns [`Error::RestoreNotApplied`] and
    /// leaves the live database as it was. The temporary file and its
    /// `-wal`, `-shm`, and `-journal` files are removed on every path.
    ///
    /// Step 4 is SQLite's backup into the open connection in one step: one
    /// write transaction, so a reader sees the old content or the new and
    /// a failure rolls back. A file swap would strand the connection on the
    /// replaced inode. The units must be stopped; this does not coordinate
    /// with other writers.
    pub async fn restore_db(&self, source: impl AsRef<Path>) -> Result<()> {
        let source = source.as_ref().to_path_buf();
        let clock = self.clock.clone();
        self.with_conn_mut(move |target| restore_into(target, &source, &clock))
            .await
    }
}

fn restore_into(target: &mut Connection, source: &Path, clock: &Clock) -> Result<()> {
    let from = open_source(source)?;
    let (epoch, generations) = read_fences(target)?;
    let live_path = target
        .path()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .ok_or(rusqlite::Error::InvalidPath(PathBuf::new()))?;

    let temporary = TemporaryDatabase::create(&live_path)?;
    let prepared = prepare_copy(
        &from,
        &temporary.path,
        Fences::Known { epoch, generations },
        clock,
    )
    .map_err(|error| Error::RestoreNotApplied(Box::new(error)))?;
    drop(from);

    // Nothing above wrote to the live database.
    replace_pages(&prepared, target)?;
    drop(prepared);
    drop(temporary);
    Ok(())
}

/// Copies every page of `prepared` into `target` in one step, which is one
/// write transaction.
fn replace_pages(prepared: &Connection, target: &mut Connection) -> Result<()> {
    let backup = Backup::new(prepared, target)?;
    backup.run_to_completion(i32::MAX, Duration::from_millis(1), None)?;
    Ok(())
}

/// Opens the database to restore from, and refuses one that this build
/// cannot use.
fn open_source(source: &Path) -> Result<Connection> {
    let display = path_text(source);
    // Read-only, so a source that is not a database is refused here rather
    // than created as an empty one.
    let from =
        Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|error| {
            match error {
                rusqlite::Error::SqliteFailure(_, _) if !source.is_file() => Error::RestoreSource {
                    path: display,
                    source: std::io::Error::new(std::io::ErrorKind::NotFound, "no such file"),
                },
                error => Error::Sqlite(error),
            }
        })?;
    // A copy that a later build migrated is refused before anything is
    // written.
    migrate::check_source(&from)?;
    Ok(from)
}

/// The fences of the replaced database, which the restored one must not
/// fall below.
enum Fences {
    Known {
        epoch: i64,
        generations: Vec<(String, i64)>,
    },
    /// The replaced database is damaged or gone.
    Unknown,
}

/// Copies `from` to `path`, migrates and fixes the copy, and checks it.
/// The returned connection is the checked copy.
fn prepare_copy(
    from: &Connection,
    path: &Path,
    fences: Fences,
    clock: &Clock,
) -> Result<Connection> {
    let mut copy = Connection::open(path)?;
    copy.pragma_update(None, "foreign_keys", true)?;
    {
        let backup = Backup::new(from, &mut copy)?;
        backup.run_to_completion(128, Duration::from_millis(1), None)?;
    }
    crate::prepare_schema(&mut copy, clock)?;

    // Keep the higher epoch and generations: a runner refuses an epoch
    // below the one it accepted, so a lower one would fence the controller
    // out. The copy may carry a holder from when it was
    // taken; the units are stopped, so none is valid. The epoch floors
    // every generation, so with unknown fences raising it is enough.
    let (live_epoch, margin, live_generations) = match fences {
        Fences::Known { epoch, generations } => (epoch, 0, generations),
        Fences::Unknown => (0, UNKNOWN_EPOCH_MARGIN, Vec::new()),
    };
    let tx = copy.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE controller_lease \
         SET epoch = max(epoch, ?) + ?, holder_id = NULL, expires_at = NULL WHERE id = 1",
        [live_epoch, margin],
    )?;
    for (object_id, generation) in live_generations {
        tx.execute(
            "INSERT INTO dispatch_generations (object_id, generation) VALUES (?, ?) \
             ON CONFLICT(object_id) DO UPDATE SET \
               generation = max(generation, excluded.generation)",
            rusqlite::params![object_id, generation],
        )?;
    }
    tx.commit()?;

    let integrity: String = copy.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(Error::RestoreCheck(format!("integrity_check: {integrity}")));
    }
    let broken: i64 =
        copy.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })?;
    if broken > 0 {
        return Err(Error::RestoreCheck(format!(
            "foreign_key_check: {broken} rows break a foreign key"
        )));
    }
    Ok(copy)
}

/// A scratch database file next to the live one. Dropping it removes the
/// file and the `-wal`, `-shm`, and `-journal` files SQLite may have made.
/// Drop the connections to it first.
struct TemporaryDatabase {
    path: PathBuf,
}

impl TemporaryDatabase {
    fn create(live: &Path) -> Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let mut name = live.as_os_str().to_os_string();
        name.push(format!(".restore-{}-{nanos}.tmp", std::process::id()));
        let path = PathBuf::from(name);
        // `create_new`: never open a file that exists.
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|source| Error::DumpDestination {
                path: path_text(&path),
                source,
            })?;
        Ok(Self { path })
    }
}

impl Drop for TemporaryDatabase {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = self.path.as_os_str().to_os_string();
            name.push(suffix);
            let _ = std::fs::remove_file(name);
        }
    }
}

/// The live controller epoch and dispatch generations, before a restore
/// replaces them. A live database that predates either table has none.
fn read_fences(conn: &Connection) -> Result<(i64, Vec<(String, i64)>)> {
    let has = |table: &str| -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?)",
            [table],
            |row| row.get(0),
        )
    };
    let epoch = if has("controller_lease")? {
        conn.query_row(
            "SELECT COALESCE(MAX(epoch), 0) FROM controller_lease",
            [],
            |row| row.get(0),
        )?
    } else {
        0
    };
    let generations = if has("dispatch_generations")? {
        let mut statement =
            conn.prepare("SELECT object_id, generation FROM dispatch_generations")?;
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    Ok((epoch, generations))
}

#[cfg(test)]
mod tests {
    use bento_types::Capacity;
    use std::path::PathBuf;
    use std::time::Duration;

    use crate::Store;
    use crate::tests::{new_test_store, seed_store, test_instance};

    #[tokio::test]
    async fn dump_db_round_trip() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        let instance = test_instance(1, "web", &owner, &host);
        store
            .create_instance(instance.clone(), Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();
        store.touch_last_seen(instance.uuid).await.unwrap();

        let output_directory = tempfile::tempdir().unwrap();
        let destination = output_directory.path().join("backup.db");
        store.dump_db(&destination).await.unwrap();
        store.delete_instance(instance.uuid).await.unwrap();

        let restored = Store::open(&destination).await.unwrap();
        let user = restored.user_by_name("alice").await.unwrap();
        assert_eq!(user.id, owner.id);
        assert_eq!(user.subnet, owner.subnet);
        let restored_instance = restored.instance(instance.uuid).await.unwrap();
        assert_eq!(restored_instance.name, "web");
        assert_eq!(restored_instance.address, instance.address);
        assert!(restored_instance.last_seen_at.is_some());
    }

    #[tokio::test]
    async fn restore_db_brings_back_what_the_dump_held() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        let instance = test_instance(1, "web", &owner, &host);
        store
            .create_instance(instance.clone(), Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();

        let output_directory = tempfile::tempdir().unwrap();
        let backup = output_directory.path().join("backup.db");
        store.dump_db(&backup).await.unwrap();

        // Whatever happened after the backup is what the restore undoes.
        store.delete_instance(instance.uuid).await.unwrap();
        assert!(store.instance(instance.uuid).await.is_err());

        store.restore_db(&backup).await.unwrap();
        assert_eq!(store.instance(instance.uuid).await.unwrap().name, "web");
        assert_eq!(store.user_by_name("alice").await.unwrap().id, owner.id);
    }

    #[tokio::test]
    async fn restore_db_refuses_a_source_that_is_not_there() {
        let store = new_test_store().await;
        let output_directory = tempfile::tempdir().unwrap();
        let error = store
            .restore_db(output_directory.path().join("absent.db"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("restore source"), "{error}");
    }

    #[tokio::test]
    async fn dump_db_refuses_existing_destination() {
        let store = new_test_store().await;
        let output_directory = tempfile::tempdir().unwrap();
        let destination = output_directory.path().join("backup.db");
        store.dump_db(&destination).await.unwrap();
        let error = store.dump_db(&destination).await.unwrap_err();
        assert!(error.to_string().contains("exists"));
    }

    #[tokio::test]
    async fn restore_db_never_lowers_the_controller_epoch_or_generations() {
        let store = new_test_store().await;
        let ttl = Duration::from_secs(30);
        for _ in 0..2 {
            store.acquire_lease("a", ttl).await.unwrap();
            store.release_lease("a").await.unwrap();
        }
        let early = store.next_dispatch_generation("web", 2).await.unwrap();
        // The copy is taken while a controller holds the lease.
        store.acquire_lease("a", ttl).await.unwrap();
        let output_directory = tempfile::tempdir().unwrap();
        let backup = output_directory.path().join("backup.db");
        store.dump_db(&backup).await.unwrap();
        store.release_lease("a").await.unwrap();
        for _ in 0..3 {
            store.acquire_lease("a", ttl).await.unwrap();
            store.release_lease("a").await.unwrap();
        }
        let late = store.next_dispatch_generation("web", 5).await.unwrap();
        assert!(late > early);

        store.restore_db(&backup).await.unwrap();

        // A runner accepted epoch 5 and refuses a lower one.
        let lease = store.acquire_lease("b", ttl).await.unwrap();
        assert!(lease.epoch > 5, "epoch went back to {}", lease.epoch);
        // The copy's holder does not block the new controller either: the
        // acquire above succeeded without waiting for a TTL.
        let next = store.next_dispatch_generation("web", 1).await.unwrap();
        assert!(next > late, "generation {next} is not above {late}");
    }

    #[tokio::test]
    async fn restore_db_refuses_a_copy_from_a_newer_build_and_keeps_the_live_data() {
        let store = new_test_store().await;
        let (owner, _host) = seed_store(&store).await;
        let output_directory = tempfile::tempdir().unwrap();
        let backup = output_directory.path().join("newer.db");
        store.dump_db(&backup).await.unwrap();
        let copy = rusqlite::Connection::open(&backup).unwrap();
        copy.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (999, 'future', 'x')",
            [],
        )
        .unwrap();
        drop(copy);

        let error = store.restore_db(&backup).await.unwrap_err();
        assert!(
            matches!(error, crate::Error::SchemaTooNew { recorded: 999, .. }),
            "{error}"
        );
        assert_eq!(store.user_by_name("alice").await.unwrap().id, owner.id);
    }

    #[tokio::test]
    async fn restore_db_brings_a_pre_migration_copy_to_the_current_schema() {
        let store = new_test_store().await;
        let output_directory = tempfile::tempdir().unwrap();
        let backup = output_directory.path().join("old.db");
        let old = rusqlite::Connection::open(&backup).unwrap();
        // An old database: no machine id, no migration record, and none of
        // the later tables.
        old.execute_batch(
            "CREATE TABLE images (
                 name TEXT PRIMARY KEY, url TEXT NOT NULL,
                 pinned_checksum TEXT, current_checksum TEXT);
             CREATE TABLE image_versions (
                 checksum TEXT PRIMARY KEY, image_name TEXT NOT NULL,
                 path TEXT NOT NULL UNIQUE, size INTEGER NOT NULL, fetched_at TEXT NOT NULL);
             CREATE TABLE image_source_versions (
                 image_name TEXT NOT NULL, source_digest TEXT NOT NULL, checksum TEXT NOT NULL,
                 PRIMARY KEY (image_name, source_digest));
             CREATE TABLE hosts (
                 id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE,
                 libvirt_uri TEXT NOT NULL, created_at TEXT NOT NULL);
             CREATE TABLE instances (
                 uuid TEXT PRIMARY KEY, name TEXT NOT NULL, owner_id INTEGER NOT NULL,
                 host_id INTEGER NOT NULL REFERENCES hosts(id));
             INSERT INTO hosts (id, name, libvirt_uri, created_at)
                 VALUES (1, 'linux', 'qemu:///system', '2026-01-01T00:00:00Z');",
        )
        .unwrap();
        drop(old);

        store.restore_db(&backup).await.unwrap();
        let hosts = store.hosts().await.unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].name, "linux");
    }

    /// Every file in the directory of the live database, by name.
    fn files_beside(live: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(live.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    async fn live_path(store: &Store) -> std::path::PathBuf {
        store
            .with_conn(|conn| Ok(std::path::PathBuf::from(conn.path().unwrap())))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn restore_db_with_a_failing_migration_leaves_the_live_database_and_no_temporary_file() {
        let store = new_test_store().await;
        let (owner, _host) = seed_store(&store).await;
        let backup_directory = tempfile::tempdir().unwrap();
        let backup = backup_directory.path().join("backup.db");
        store.dump_db(&backup).await.unwrap();
        store.set_runner_prefix(25).await.unwrap();
        let live = live_path(&store).await;
        let files_before = files_beside(&live);

        // A copy whose `tokens` table cannot be rebuilt fails in the
        // migrations, after the copy was made.
        let broken = rusqlite::Connection::open(&backup).unwrap();
        broken
            .execute_batch(
                "DROP TABLE tokens; CREATE TABLE tokens (id INTEGER PRIMARY KEY, \
                 expires_at TEXT NOT NULL); DELETE FROM schema_migrations WHERE version >= 9;",
            )
            .unwrap();
        drop(broken);

        let error = store.restore_db(&backup).await.unwrap_err();

        assert!(
            matches!(error, crate::Error::RestoreNotApplied(_)),
            "{error}"
        );
        assert!(error.to_string().contains("live database is unchanged"));
        // Live data is as it was, including what changed after the backup.
        assert_eq!(store.user_by_name("alice").await.unwrap().id, owner.id);
        let prefix: i64 = store
            .with_conn(|conn| {
                Ok(conn.query_row("SELECT runner_prefix FROM deployment", [], |r| r.get(0))?)
            })
            .await
            .unwrap();
        assert_eq!(prefix, 25);
        assert_eq!(files_beside(&live), files_before);
    }

    #[tokio::test]
    async fn restore_db_refuses_a_corrupt_source_and_keeps_the_live_database() {
        let store = new_test_store().await;
        let (owner, _host) = seed_store(&store).await;
        let backup_directory = tempfile::tempdir().unwrap();
        let backup = backup_directory.path().join("garbage.db");
        std::fs::write(&backup, vec![0xAB_u8; 8192]).unwrap();
        let live = live_path(&store).await;
        let files_before = files_beside(&live);

        assert!(store.restore_db(&backup).await.is_err());

        assert_eq!(store.user_by_name("alice").await.unwrap().id, owner.id);
        assert_eq!(files_beside(&live), files_before);
    }

    #[tokio::test]
    async fn restore_db_refuses_a_copy_that_breaks_a_foreign_key() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        let instance = test_instance(1, "web", &owner, &host);
        store
            .create_instance(instance.clone(), Duration::ZERO, Capacity::unbounded())
            .await
            .unwrap();
        let backup_directory = tempfile::tempdir().unwrap();
        let backup = backup_directory.path().join("backup.db");
        store.dump_db(&backup).await.unwrap();
        let copy = rusqlite::Connection::open(&backup).unwrap();
        copy.execute_batch("PRAGMA foreign_keys = OFF; UPDATE instances SET owner_id = 999;")
            .unwrap();
        drop(copy);
        let live = live_path(&store).await;
        let files_before = files_beside(&live);

        let error = store.restore_db(&backup).await.unwrap_err();

        assert!(error.to_string().contains("unchanged"), "{error}");
        assert_eq!(
            store.instance(instance.uuid).await.unwrap().owner_id,
            owner.id
        );
        assert_eq!(files_beside(&live), files_before);
    }

    #[tokio::test]
    async fn restore_db_of_an_old_copy_ends_current_with_the_epoch_rules_true() {
        let store = new_test_store().await;
        let ttl = Duration::from_secs(30);
        for _ in 0..3 {
            store.acquire_lease("a", ttl).await.unwrap();
            store.release_lease("a").await.unwrap();
        }
        let backup_directory = tempfile::tempdir().unwrap();
        let backup = backup_directory.path().join("old.db");
        let old = rusqlite::Connection::open(&backup).unwrap();
        old.execute_batch(
            "CREATE TABLE hosts (
                 id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE,
                 libvirt_uri TEXT NOT NULL, created_at TEXT NOT NULL);
             INSERT INTO hosts (id, name, libvirt_uri, created_at)
                 VALUES (1, 'linux', 'qemu:///system', '2026-01-01T00:00:00Z');",
        )
        .unwrap();
        drop(old);
        let live = live_path(&store).await;
        let files_before = files_beside(&live);

        store.restore_db(&backup).await.unwrap();

        let version: i64 = store
            .with_conn(|conn| {
                Ok(
                    conn.query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                        row.get(0)
                    })?,
                )
            })
            .await
            .unwrap();
        assert_eq!(version, 16);
        assert_eq!(store.hosts().await.unwrap()[0].name, "linux");
        let lease = store.acquire_lease("b", ttl).await.unwrap();
        assert!(lease.epoch > 3, "epoch went back to {}", lease.epoch);
        // The live database keeps its WAL mode and no scratch file stays.
        let mode: String = store
            .with_conn(|conn| Ok(conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?))
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        assert_eq!(files_beside(&live), files_before);
    }

    /// A database file with one user, and a backup made before a later epoch.
    async fn live_and_backup(directory: &std::path::Path) -> (PathBuf, PathBuf) {
        let (live, backup) = (directory.join("bento.db"), directory.join("backup.db"));
        let ttl = Duration::from_secs(30);
        let store = Store::open(&live).await.unwrap();
        seed_store(&store).await;
        store.dump_db(&backup).await.unwrap();
        for _ in 0..3 {
            store.acquire_lease("a", ttl).await.unwrap();
            store.release_lease("a").await.unwrap();
        }
        store.close().await.unwrap();
        (live, backup)
    }

    async fn next_epoch(live: &std::path::Path) -> i64 {
        let store = Store::open(live).await.unwrap();
        assert!(store.user_by_name("alice").await.is_ok());
        let lease = store
            .acquire_lease("b", Duration::from_secs(30))
            .await
            .unwrap();
        store.close().await.unwrap();
        lease.epoch
    }

    #[tokio::test]
    async fn restore_file_undoes_an_upgrade_that_migrated_the_live_database() {
        // The rollback that install.sh prints: the old build restores its
        // copy over a database that the new build migrated.
        let directory = tempfile::tempdir().unwrap();
        let (live, backup) = live_and_backup(directory.path()).await;
        let newer = rusqlite::Connection::open(&live).unwrap();
        newer
            .execute_batch(
                "CREATE TABLE from_the_future (x); \
                 INSERT INTO schema_migrations (version, name, applied_at) VALUES (999, 'future', 'x');",
            )
            .unwrap();
        drop(newer);
        assert!(matches!(
            Store::open(&live).await,
            Err(crate::Error::SchemaTooNew { recorded: 999, .. })
        ));

        let aside = directory.path().join("aside.db");
        let replaced = super::restore_file(&live, &backup, &aside).await.unwrap();

        assert_eq!(replaced, super::Replaced::Copied);
        // The epoch follows the replaced database, not the backup.
        assert_eq!(next_epoch(&live).await, 4);
        let kept = rusqlite::Connection::open(&aside).unwrap();
        assert!(kept.prepare("SELECT x FROM from_the_future").is_ok());
    }

    #[tokio::test]
    async fn restore_file_replaces_a_damaged_live_database_and_keeps_it() {
        let directory = tempfile::tempdir().unwrap();
        let (live, backup) = live_and_backup(directory.path()).await;
        let damaged = vec![0xAA_u8; 8192];
        std::fs::write(&live, &damaged).unwrap();
        // An old WAL must not be replayed into the restored file.
        std::fs::write(directory.path().join("bento.db-wal"), b"stale").unwrap();

        let aside = directory.path().join("aside.db");
        let replaced = super::restore_file(&live, &backup, &aside).await.unwrap();

        assert_eq!(replaced, super::Replaced::MovedAside);
        assert_eq!(std::fs::read(&aside).unwrap(), damaged);
        // No runner can have accepted a higher epoch.
        assert!(next_epoch(&live).await > super::UNKNOWN_EPOCH_MARGIN);
    }

    #[tokio::test]
    async fn restore_file_fills_an_empty_place_and_refuses_a_bad_source() {
        let directory = tempfile::tempdir().unwrap();
        let (live, backup) = live_and_backup(directory.path()).await;
        let aside = directory.path().join("aside.db");

        let elsewhere = directory.path().join("new-machine.db");
        assert_eq!(
            super::restore_file(&elsewhere, &backup, &aside)
                .await
                .unwrap(),
            super::Replaced::Missing
        );
        assert!(next_epoch(&elsewhere).await > super::UNKNOWN_EPOCH_MARGIN);

        let garbage = directory.path().join("garbage.db");
        std::fs::write(&garbage, vec![0xAB_u8; 8192]).unwrap();
        assert!(super::restore_file(&live, &garbage, &aside).await.is_err());
        assert!(!aside.exists());
        assert_eq!(next_epoch(&live).await, 4);
    }
}
