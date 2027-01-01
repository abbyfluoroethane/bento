//! The SQLite database: the one record of users, VMs, and machines.
//!
//! Calls are synchronous. A query takes microseconds. One connection writes,
//! inside `block_in_place`, which keeps the runtime moving when another process
//! holds the write lock. Reads go to a few read-only connections: in WAL mode
//! they do not wait for a writer, so they run in place.

/// Builds a struct from the columns named like its fields. What follows a `;`
/// is built some other way.
macro_rules! from_row {
    ($row:ident => $type:ident { $($column:ident),+ $(; $($field:ident: $value:expr),+)? }) => {
        $type { $($column: $row.get(stringify!($column))?,)+ $($($field: $value,)+)? }
    };
}

mod fleet;
mod vms;

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::{NonNull, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};
use std::time::Duration;

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Params, Row, Transaction, TransactionBehavior, ffi,
    params,
};
use tokio::runtime::{Handle, RuntimeFlavor};

pub use fleet::{HostReport, ImageStatus};
pub use vms::{NewVm, Policy, Share, Usage};

use crate::error::{Context, Result, bail, not_found, refuse};
use crate::net;
use crate::types::{Prefix, Time, User, UserId, lock_unpoison};

const SCHEMA: &str = include_str!("schema.sql");
const SCHEMA_VERSION: i64 = 16;

/// Upgrades from the versions that real deployments of 0.9 stopped at.
const MIGRATIONS: [(i64, &str, &str); 2] = [
    (
        15,
        "instance_hardware_state",
        "ALTER TABLE instances ADD COLUMN hardware TEXT NOT NULL DEFAULT 'current' \
         CHECK (hardware IN ('current', 'restart-pending'))",
    ),
    (
        16,
        "oauth_records",
        "CREATE TABLE IF NOT EXISTS oauth_records (kind TEXT NOT NULL, key TEXT NOT NULL, \
         body TEXT NOT NULL, client TEXT, family TEXT, subject TEXT, alt TEXT, expires_at INTEGER, \
         PRIMARY KEY (kind, key)) WITHOUT ROWID",
    ),
];

/// Indexes that 0.9 ignores, so they need no new schema version.
const INDEXES: &str = "
    CREATE INDEX IF NOT EXISTS idx_instances_host ON instances(host_id);
    CREATE INDEX IF NOT EXISTS idx_shares_user ON shares(user_id);
    CREATE INDEX IF NOT EXISTS idx_ssh_keys_user ON ssh_keys(user_id);
    CREATE INDEX IF NOT EXISTS idx_oauth_records_expires ON oauth_records(expires_at)
        WHERE expires_at IS NOT NULL;
";

/// Set on every connection. The timeout comes first: what follows can find the
/// database locked.
const PRAGMAS: &str = "PRAGMA busy_timeout = 5000; PRAGMA temp_store = MEMORY; \
                       PRAGMA cache_size = -16000; PRAGMA mmap_size = 67108864;";

const READERS: usize = 4;
const CACHED_STATEMENTS: usize = 128;

pub struct Store {
    // Before the writer, so that they close first. The last connection to close
    // folds the write-ahead log into the database, and only the writer can.
    readers: Vec<Mutex<Connection>>,
    writer: Mutex<Connection>,
    next_reader: AtomicUsize,
    generation: AtomicU64,
    /// Points into the mapping of the first reader, so it lives as long.
    shm: Option<WalShm>,
    /// `None` for a database in memory.
    path: Option<PathBuf>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let open = || -> Result<Self> {
            // `proxy` and `sshd` can be the first to start.
            if let Some(directory) = path.parent() {
                std::fs::create_dir_all(directory)?;
            }
            let mut writer = configure(Connection::open(path)?)?;
            writer.execute_batch(
                "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;",
            )?;
            prepare(&mut writer)?;
            let readers = std::iter::repeat_with(|| reader(path).map(Mutex::new))
                .take(READERS)
                .collect::<Result<_>>()?;
            Ok(Self::new(writer, readers, Some(path.to_owned())))
        };
        open().with_context(|| format!("open database {}", path.display()))
    }

    /// A database that lives as long as the `Store`. It has no readers, so the
    /// writer answers everything.
    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let mut writer = configure(Connection::open_in_memory()?)?;
        writer.execute_batch("PRAGMA foreign_keys = ON;")?;
        prepare(&mut writer)?;
        Ok(Self::new(writer, Vec::new(), None))
    }

    fn new(writer: Connection, readers: Vec<Mutex<Connection>>, path: Option<PathBuf>) -> Self {
        Self {
            shm: readers.first().and_then(|conn| WalShm::of(&lock_unpoison(conn))),
            readers,
            writer: Mutex::new(writer),
            next_reader: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
            path,
        }
    }

    /// Differs after a commit, by this `Store` or by another process. It is a
    /// hash, so compare it only for equality. It takes no lock and makes no
    /// system call, except in memory or in the middle of a commit.
    pub fn version(&self) -> u64 {
        let seen = self.shm.as_ref().and_then(WalShm::stamp);
        let seen = seen.unwrap_or_else(|| self.data_version().unwrap_or(0));
        mix(mix(self.generation.load(Ordering::Acquire)) ^ seen)
    }

    /// Changes after any other connection committed: the writer of this `Store`,
    /// or another process. A database in memory has neither, so it never
    /// changes there.
    pub fn data_version(&self) -> Result<u64> {
        // Each connection counts on its own, so the same one always answers.
        let conn = lock_unpoison(self.readers.first().unwrap_or(&self.writer));
        Ok(conn.prepare_cached("PRAGMA data_version")?.query_row([], first)?)
    }

    fn read<T>(&self, work: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        if self.readers.is_empty() {
            return blocking(|| work(&lock_unpoison(&self.writer)));
        }
        let next = self.next_reader.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        work(&lock_unpoison(&self.readers[next]))
    }

    fn write<T>(&self, work: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let value = blocking(|| work(&mut lock_unpoison(&self.writer)));
        // After the commit: who sees the new number also reads the new rows.
        self.generation.fetch_add(1, Ordering::Release);
        value
    }

    fn tx<T>(&self, work: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        self.write(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = work(&tx)?;
            tx.commit()?;
            Ok(value)
        })
    }

    /// Runs one statement that writes, and counts the rows it changed.
    fn run(&self, sql: &str, params: impl Params) -> Result<usize> {
        self.write(|conn| Ok(conn.prepare_cached(sql)?.execute(params)?))
    }

    fn exec(&self, sql: &str, params: impl Params) -> Result<()> {
        self.run(sql, params).map(drop)
    }

    /// Only for queries: a statement that writes goes through `write`.
    fn one<T>(&self, sql: &str, params: impl Params, read: impl ReadRow<T>) -> Result<Option<T>> {
        self.read(|conn| one(conn, sql, params, read))
    }

    fn all<T>(&self, sql: &str, params: impl Params, read: impl ReadRow<T>) -> Result<Vec<T>> {
        self.read(|conn| all(conn, sql, params, read))
    }

    /// Writes a consistent copy, with everything still in the write-ahead log.
    /// It reads on its own connection, so other calls go on meanwhile.
    pub fn dump(&self, destination: &Path) -> Result<()> {
        if destination.exists() {
            bail!("{} already exists", destination.display());
        }
        let copy = |conn: &Connection| {
            conn.backup("main", destination, None)
                .with_context(|| format!("copy the database to {}", destination.display()))
        };
        blocking(|| -> Result<()> {
            let Some(path) = &self.path else { return copy(&lock_unpoison(&self.writer)) };
            let source = reader(path)?;
            // One snapshot for the whole copy, or each write from elsewhere would
            // start it over.
            source.execute_batch("BEGIN; SELECT 1 FROM sqlite_master LIMIT 1;")?;
            copy(&source)
        })
    }
}

/// The header of SQLite's WAL index, in memory that every process maps: two
/// copies of 12 words. A commit writes the second, then the first.
struct WalShm(NonNull<[AtomicU32; 24]>);

// SAFETY: the words are shared memory, and are only read, atomically.
unsafe impl Send for WalShm {}
unsafe impl Sync for WalShm {}

impl WalShm {
    /// SQLite's own mapping. `conn` must have read from a database in WAL mode,
    /// and must stay open as long as `self` lives.
    ///
    /// Do not open the `-shm` file instead: closing any descriptor of a file
    /// drops every POSIX lock the process holds on it, those of SQLite too.
    fn of(conn: &Connection) -> Option<Self> {
        let mut file: *mut ffi::sqlite3_file = null_mut();
        let mut region: *mut c_void = null_mut();
        // SAFETY: SQLite hands out the open file of a live connection. Methods
        // from version 2 on have `xShmMap`, which here maps region 0, 32 KiB
        // that SQLite has mapped already, and does not grow the file.
        unsafe {
            let (op, out) = (ffi::SQLITE_FCNTL_FILE_POINTER, (&raw mut file).cast());
            let found = ffi::sqlite3_file_control(conn.handle(), c"main".as_ptr(), op, out);
            if found != ffi::SQLITE_OK {
                return None;
            }
            let methods = file.as_ref()?.pMethods.as_ref().filter(|it| it.iVersion >= 2)?;
            let mapped = methods.xShmMap?(file, 0, 32 * 1024, 0, &raw mut region);
            if mapped != ffi::SQLITE_OK && mapped != ffi::SQLITE_READONLY {
                return None;
            }
        }
        NonNull::new(region.cast()).map(Self)
    }

    /// A hash of the change counter, size, checksums, and salts. `None` while a
    /// commit is between the two copies.
    fn stamp(&self) -> Option<u64> {
        // SAFETY: the region stays mapped while the connection is open.
        let words = unsafe { self.0.as_ref() };
        let copy = |at: usize| -> [u32; 12] {
            std::array::from_fn(|i| words[at + i].load(Ordering::Relaxed))
        };
        let head = copy(0);
        fence(Ordering::Acquire);
        let fold = |hash, &word: &u32| mix(hash ^ u64::from(word));
        (head == copy(12)).then(|| head[2..10].iter().fold(0, fold))
    }
}

/// SplitMix64: a change of one bit changes about half of the result.
fn mix(x: u64) -> u64 {
    let x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn configure(conn: Connection) -> Result<Connection> {
    conn.execute_batch(PRAGMAS)?;
    conn.set_prepared_statement_cache_capacity(CACHED_STATEMENTS);
    Ok(conn)
}

fn reader(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = configure(Connection::open_with_flags(path, flags)?)?;
    // The read opens the log, so that `WalShm::of` finds its index mapped.
    conn.execute_batch("PRAGMA query_only = ON; SELECT 1 FROM sqlite_master LIMIT 1;")?;
    Ok(conn)
}

/// `block_in_place` on a multi-threaded runtime. On a current-thread one it
/// would panic, and outside a runtime there is nothing to keep moving.
fn blocking<T>(work: impl FnOnce() -> T) -> T {
    match Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
        _ => work(),
    }
}

/// Turns a row into a value.
trait ReadRow<T>: FnMut(&Row<'_>) -> rusqlite::Result<T> {}
impl<T, F: FnMut(&Row<'_>) -> rusqlite::Result<T>> ReadRow<T> for F {}

fn one<T>(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    read: impl ReadRow<T>,
) -> Result<Option<T>> {
    Ok(conn.prepare_cached(sql)?.query_row(params, read).optional()?)
}

fn all<T>(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    read: impl ReadRow<T>,
) -> Result<Vec<T>> {
    let mut statement = conn.prepare_cached(sql)?;
    let rows = statement.query_map(params, read)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The first column of a row.
fn first<T: rusqlite::types::FromSql>(row: &Row<'_>) -> rusqlite::Result<T> {
    row.get(0)
}

fn prepare(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let tables: i64 = tx.query_row("SELECT COUNT(*) FROM sqlite_master", [], first)?;
    if tables == 0 {
        tx.execute_batch(SCHEMA)?;
    } else {
        upgrade(&tx)?;
    }
    tx.execute_batch(INDEXES)?;
    Ok(tx.commit()?)
}

fn upgrade(tx: &Transaction<'_>) -> Result<()> {
    let version: i64 = tx
        .query_row("SELECT COALESCE(MAX(version), 0) FROM schema_migrations", [], first)
        .context("this is not a Bento database")?;
    if version > SCHEMA_VERSION {
        bail!("it has schema {version} and this bentod knows {SCHEMA_VERSION}: run a newer bentod");
    }
    if version < MIGRATIONS[0].0 - 1 {
        bail!("it has schema {version}: run any command of bentod 0.9 on it once, then try again");
    }
    for (number, name, sql) in MIGRATIONS.iter().filter(|(number, ..)| *number > version) {
        tx.execute_batch(sql)?;
        tx.execute(
            "INSERT INTO schema_migrations VALUES (?, ?, ?)",
            params![number, name, Time::now()],
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------- users

fn read_user(row: &Row<'_>) -> rusqlite::Result<User> {
    Ok(from_row!(row => User { id, name, email, subnet, created_at }))
}

impl Store {
    pub fn user(&self, id: UserId) -> Result<User> {
        self.one("SELECT * FROM users WHERE id = ?", [id], read_user)?.ok_or_else(not_found)
    }

    pub fn user_named(&self, name: &str) -> Result<User> {
        self.one("SELECT * FROM users WHERE name = ?", [name], read_user)?
            .ok_or_else(|| refuse(404, format!("no user named {name}")))
    }

    pub fn user_with_subject(&self, subject: &str) -> Result<Option<User>> {
        self.one("SELECT * FROM users WHERE oidc_subject = ?", [subject], read_user)
    }

    pub fn users(&self) -> Result<Vec<User>> {
        self.all("SELECT * FROM users ORDER BY name", [], read_user)
    }

    /// Creates an account with the first free /24, under `preferred` or, when
    /// that is taken, `preferred-2` and so on.
    pub fn register_user(
        &self,
        preferred: &str,
        email: &str,
        subject: &str,
        range: Prefix,
    ) -> Result<User> {
        self.tx(|tx| {
            let names: Vec<String> = all(tx, "SELECT name FROM users", [], first)?;
            let used: Vec<Prefix> = all(tx, "SELECT subnet FROM users", [], first)?;
            let name = std::iter::once(preferred.to_owned())
                .chain((2..).map(|number| format!("{preferred}-{number}")))
                .find(|name| !names.contains(name))
                .expect("an endless list has a free name");
            let subnet = net::user_subnets(range)
                .find(|subnet| !used.contains(subnet))
                .context("no free /24 left in private_range")?;
            tx.execute(
                "INSERT INTO users (name, email, oidc_subject, subnet, created_at) VALUES (?, ?, ?, ?, ?)",
                params![name, email, subject, subnet, Time::now()],
            )?;
            let sql = "SELECT * FROM users WHERE id = ?";
            Ok(tx.query_row(sql, [tx.last_insert_rowid()], read_user)?)
        })
    }
}

// ------------------------------------------------------------- SSH keys

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct SshKey {
    pub id: i64,
    pub fingerprint: String,
    pub comment: String,
    pub public_key: String,
    pub created_at: Time,
}

fn read_key(row: &Row<'_>) -> rusqlite::Result<SshKey> {
    Ok(from_row!(row => SshKey { id, fingerprint, comment, public_key, created_at }))
}

/// A key someone connected with, waiting for a browser to claim it.
#[derive(Debug, Clone)]
pub struct Pairing {
    pub id: i64,
    pub public_key: String,
    pub fingerprint: String,
    pub comment: String,
    pub expires_at: Time,
    pub linked_user: Option<UserId>,
}

fn read_pairing(row: &Row<'_>) -> rusqlite::Result<Pairing> {
    Ok(from_row!(row => Pairing {
        id, public_key, fingerprint, comment, expires_at;
        linked_user: row.get("linked_user_id")?
    }))
}

fn insert_key(
    tx: &Transaction<'_>,
    user: UserId,
    public_key: &str,
    fingerprint: &str,
    comment: &str,
) -> Result<SshKey> {
    let added = tx.execute(
        "INSERT INTO ssh_keys (user_id, public_key, fingerprint, comment, created_at) \
         VALUES (?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
        params![user, public_key, fingerprint, comment, Time::now()],
    )?;
    if added == 0 {
        return Err(refuse(409, "that SSH key is already registered"));
    }
    let sql = "SELECT * FROM ssh_keys WHERE fingerprint = ?";
    Ok(tx.query_row(sql, [fingerprint], read_key)?)
}

impl Store {
    pub fn ssh_keys(&self, user: UserId) -> Result<Vec<SshKey>> {
        self.all("SELECT * FROM ssh_keys WHERE user_id = ? ORDER BY id", [user], read_key)
    }

    pub fn add_ssh_key(
        &self,
        user: UserId,
        public_key: &str,
        fingerprint: &str,
        comment: &str,
    ) -> Result<SshKey> {
        self.tx(|tx| insert_key(tx, user, public_key, fingerprint, comment))
    }

    pub fn delete_ssh_key(&self, user: UserId, id: i64) -> Result<()> {
        match self.run("DELETE FROM ssh_keys WHERE id = ? AND user_id = ?", params![id, user])? {
            0 => Err(refuse(404, format!("you have no key with id {id}"))),
            _ => Ok(()),
        }
    }

    pub fn user_with_key(&self, fingerprint: &str) -> Result<Option<User>> {
        let sql =
            "SELECT * FROM users WHERE id = (SELECT user_id FROM ssh_keys WHERE fingerprint = ?)";
        self.one(sql, [fingerprint], read_user)
    }

    pub fn create_pairing(
        &self,
        token_hash: &str,
        public_key: &str,
        fingerprint: &str,
        comment: &str,
        expires_at: Time,
    ) -> Result<i64> {
        self.tx(|tx| {
            let now = Time::now();
            tx.execute(
                "DELETE FROM pairings WHERE linked_user_id IS NULL AND expires_at <= ?",
                [now],
            )?;
            tx.execute(
                "INSERT INTO pairings (token_hash, public_key, fingerprint, comment, created_at, expires_at) \
                 VALUES (?, ?, ?, ?, ?, ?)",
                params![token_hash, public_key, fingerprint, comment, now, expires_at],
            )?;
            Ok(tx.last_insert_rowid())
        })
    }

    pub fn pairing(&self, token_hash: &str) -> Result<Option<Pairing>> {
        self.one("SELECT * FROM pairings WHERE token_hash = ?", [token_hash], read_pairing)
    }

    pub fn paired_user(&self, id: i64) -> Result<Option<User>> {
        let sql =
            "SELECT * FROM users WHERE id = (SELECT linked_user_id FROM pairings WHERE id = ?)";
        self.one(sql, [id], read_user)
    }

    /// Uses a link once: registers its key for `user`.
    pub fn link(&self, pairing: &Pairing, user: UserId) -> Result<()> {
        self.tx(|tx| {
            let claimed = tx.execute(
                "UPDATE pairings SET linked_user_id = ? \
                 WHERE id = ? AND linked_user_id IS NULL AND expires_at > ?",
                params![user, pairing.id, Time::now()],
            )?;
            if claimed == 0 {
                return Err(refuse(410, "This link was already used, or it ran out of time."));
            }
            insert_key(tx, user, &pairing.public_key, &pairing.fingerprint, &pairing.comment)?;
            Ok(())
        })
    }
}

// ---------------------------------------------------- controller lease

impl Store {
    /// Takes the lease for a new controller process and returns its epoch, or
    /// until when another one holds it.
    ///
    /// The epoch is at least the current Unix time, so a controller that
    /// starts later always outranks one that started before it, even on a
    /// database restored from an old copy.
    pub fn acquire_lease(&self, holder: &str, ttl: Duration) -> Result<Result<i64, Time>> {
        self.tx(|tx| {
            let now = Time::now();
            let held = "SELECT expires_at FROM controller_lease WHERE holder_id IS NOT NULL";
            let held: Option<Time> = one(tx, held, [], first)?;
            if let Some(until) = held.filter(|until| *until > now) {
                return Ok(Err(until));
            }
            tx.execute(
                "UPDATE controller_lease SET holder_id = ?, epoch = MAX(epoch + 1, ?), expires_at = ?",
                params![holder, now.0.unix_timestamp(), now.after(ttl)],
            )?;
            Ok(Ok(tx.query_row("SELECT epoch FROM controller_lease", [], first)?))
        })
    }

    pub fn renew_lease(&self, holder: &str, ttl: Duration) -> Result<bool> {
        let until = Time::now().after(ttl);
        let sql = "UPDATE controller_lease SET expires_at = ? WHERE holder_id = ?";
        Ok(self.run(sql, params![until, holder])? == 1)
    }

    /// Whether a controller uses this database now.
    pub fn in_use(&self) -> Result<bool> {
        let until: Option<Option<Time>> =
            self.one("SELECT expires_at FROM controller_lease", [], first)?;
        Ok(until.flatten().is_some_and(|until| until > Time::now()))
    }

    /// Frees the lease, whoever holds it. A backup carries the lease of the
    /// controller that ran while it was made.
    pub fn clear_lease(&self) -> Result<()> {
        self.exec("UPDATE controller_lease SET holder_id = NULL, expires_at = NULL", [])
    }

    pub fn release_lease(&self, holder: &str) -> Result<()> {
        let sql =
            "UPDATE controller_lease SET holder_id = NULL, expires_at = NULL WHERE holder_id = ?";
        self.exec(sql, [holder])
    }
}

// ------------------------------------------------------- OAuth records

/// One record of the MCP connector's OAuth server. `body` is JSON.
#[derive(Debug, Clone, Default)]
pub struct OauthRecord {
    pub key: String,
    pub body: String,
    pub client: Option<String>,
    pub family: Option<String>,
    pub subject: Option<String>,
    pub expires_at: Option<Time>,
}

fn nanos(time: Time) -> i64 {
    i64::try_from(time.0.unix_timestamp_nanos()).unwrap_or(i64::MAX)
}

fn read_oauth(row: &Row<'_>) -> rusqlite::Result<OauthRecord> {
    Ok(from_row!(row => OauthRecord { key, body, client, family, subject; expires_at: None }))
}

/// The OAuth records on one connection. Inside [`Store::tx_oauth`], a code is
/// taken and its tokens are put in one transaction.
pub struct OauthTx<'a>(&'a Connection);

impl OauthTx<'_> {
    pub fn put_oauth(&self, kind: &str, record: &OauthRecord) -> Result<()> {
        let sql = "INSERT OR REPLACE INTO oauth_records \
                   (kind, key, body, client, family, subject, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?)";
        self.0.prepare_cached(sql)?.execute(params![
            kind,
            record.key,
            record.body,
            record.client,
            record.family,
            record.subject,
            record.expires_at.map(nanos)
        ])?;
        Ok(())
    }

    pub fn oauth(&self, kind: &str, key: &str) -> Result<Option<OauthRecord>> {
        let sql = "SELECT * FROM oauth_records WHERE kind = ? AND key = ? \
                   AND (expires_at IS NULL OR expires_at > ?)";
        one(self.0, sql, params![kind, key, nanos(Time::now())], read_oauth)
    }

    /// Reads a record and deletes it, so that nobody can use it twice.
    pub fn take_oauth(&self, kind: &str, key: &str) -> Result<Option<OauthRecord>> {
        let sql = "DELETE FROM oauth_records WHERE kind = ? AND key = ? \
                   AND (expires_at IS NULL OR expires_at > ?) RETURNING *";
        one(self.0, sql, params![kind, key, nanos(Time::now())], read_oauth)
    }

    /// Revokes every credential that came from one sign-in.
    pub fn revoke_family(&self, family: &str) -> Result<usize> {
        let sql = "DELETE FROM oauth_records WHERE family = ?";
        Ok(self.0.prepare_cached(sql)?.execute([family])?)
    }
}

impl Store {
    /// Runs `work` in one write transaction. An error undoes all of it. `work`
    /// must not call the `Store`: the writer is taken.
    pub fn tx_oauth<T>(&self, work: impl FnOnce(&OauthTx<'_>) -> Result<T>) -> Result<T> {
        self.tx(|tx| work(&OauthTx(tx)))
    }

    pub fn put_oauth(&self, kind: &str, record: &OauthRecord) -> Result<()> {
        self.write(|conn| OauthTx(conn).put_oauth(kind, record))
    }

    pub fn oauth(&self, kind: &str, key: &str) -> Result<Option<OauthRecord>> {
        self.read(|conn| OauthTx(conn).oauth(kind, key))
    }

    pub fn oauth_of(&self, kind: &str, subject: &str) -> Result<Vec<OauthRecord>> {
        let sql = "SELECT * FROM oauth_records WHERE kind = ? AND subject = ? \
                   AND (expires_at IS NULL OR expires_at > ?)";
        self.all(sql, params![kind, subject, nanos(Time::now())], read_oauth)
    }

    /// Revokes every credential a user gave an app.
    pub fn revoke_app(&self, subject: &str, client: &str) -> Result<usize> {
        let sql = "DELETE FROM oauth_records WHERE subject = ? AND client = ? AND kind <> 'client'";
        self.run(sql, [subject, client])
    }

    pub fn sweep_oauth(&self) -> Result<usize> {
        self.run("DELETE FROM oauth_records WHERE expires_at <= ?", [nanos(Time::now())])
    }
}

#[cfg(test)]
pub mod tests;
