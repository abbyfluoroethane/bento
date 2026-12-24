//! SQLite persistence for the control plane.
//!
//! The control plane is the only writer. One shared connection
//! serializes every operation in this process, so a check and its insert
//! cannot interleave.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bento_types::SlotNumber;
use rusqlite::{Connection, Transaction, TransactionBehavior};
use time::OffsetDateTime;

mod dump;
mod hosts;
mod images;
mod instances;
mod lease;
pub(crate) mod migrate;
mod names;
mod oauth;
mod observations;
mod pairings;
mod placement;
mod shares;
mod slots;
mod sshkeys;
mod tokens;
mod users;

pub use dump::{Replaced, restore_file};
pub use oauth::{OauthFilter, OauthRecord, OauthTx};
pub use observations::{HostSeen, NetworkResult, Observation};
pub use placement::Placement;
pub use users::Usage;

/// The baseline schema. Later changes are migrations.
pub const SCHEMA_SQL: &str = include_str!("schema.sql");

/// Any failure from the Bento data layer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A lookup or scoped delete matched no row.
    #[error("not found")]
    NotFound,
    /// A live instance already holds the requested deployment-wide name.
    #[error("name is taken by an existing instance")]
    NameTaken,
    /// Another row already holds this public key. The message
    /// does not say whose key it is.
    #[error("that SSH key is already registered")]
    SshKeyTaken,
    /// A create or resize would provision more than the host holds. `resource` is `memory` or `disk`, and the three
    /// numbers share that resource's unit.
    #[error(
        "the host has no room: the {resource} limit is {limit}, {used} provisioned, {requested} requested"
    )]
    Capacity {
        resource: &'static str,
        used: u64,
        requested: u64,
        limit: u64,
    },
    /// A released name is still reserved for its previous owner.
    /// `remaining` feeds the error message shown by the CLI.
    #[error(
        "name {name:?} was released by another user and is in cooldown for another {remaining:?}"
    )]
    NameCooldown { name: String, remaining: Duration },
    /// Every `/24` in the configured private range is allocated.
    #[error("no free /24 left in the private range")]
    SubnetsExhausted,
    /// The supplied private range cannot be divided into IPv4 `/24`s.
    #[error("private range {0}")]
    InvalidPrivateRange(String),
    /// A database dump never replaces an existing file.
    #[error("dump destination {path} already exists")]
    DumpDestinationExists { path: String },
    /// Another controller process holds the lease.
    #[error("the controller lease is held by {holder} until {expires_at}")]
    LeaseHeld {
        holder: String,
        expires_at: OffsetDateTime,
    },
    /// This process no longer holds the lease it tried to renew. It must
    /// stop dispatching: a later controller has raised the epoch.
    #[error("the controller lease was lost")]
    LeaseLost,
    /// The runner prefix must be 24, 25, 26, or 27.
    #[error("runner prefix {0} is not 24, 25, 26, or 27")]
    RunnerPrefix(u8),
    /// A smaller prefix would leave an owned slot with no number.
    #[error("prefix {prefix} has no room for slot {slot}, which is owned")]
    RunnerPrefixStrandsSlot { prefix: u8, slot: SlotNumber },
    /// A merge would give one prefix two owners.
    #[error("prefix {prefix} would merge slots with different owners into slot {slot}")]
    RunnerPrefixSplitsOwners { prefix: u8, slot: SlotNumber },
    /// The slot number is outside what the runner prefix divides into.
    #[error("slot {slot} does not exist: the deployment has {count}")]
    NoSuchSlot { slot: SlotNumber, count: u32 },
    /// Instances still hold addresses the slot supplied.
    #[error("slot {slot} still holds {occupied} instances of another host")]
    SlotInUse { slot: SlotNumber, occupied: usize },
    /// No runner can take a new instance. `reasons` names each
    /// runner and why it was refused.
    #[error("no runner can take this instance: {reasons}")]
    NoPlacement { reasons: String },
    /// A restore source must exist and be a readable SQLite database.
    #[error("restore source {path}")]
    RestoreSource {
        path: String,
        #[source]
        source: std::io::Error,
    },
    /// A restore failed while it prepared the copy. The live database is
    /// unchanged.
    #[error("restore failed before the swap, the live database is unchanged")]
    RestoreNotApplied(#[source] Box<Error>),
    /// The checked copy could not take the place of the live file.
    #[error("replace database {path}")]
    ReplaceLive {
        path: String,
        #[source]
        source: std::io::Error,
    },
    /// The prepared copy failed a check. Only seen inside
    /// [`Error::RestoreNotApplied`].
    #[error("the restored copy failed {0}")]
    RestoreCheck(String),
    /// The dump destination could not be inspected or created.
    #[error("dump destination {path}")]
    DumpDestination {
        path: String,
        #[source]
        source: std::io::Error,
    },
    /// A later build wrote a migration this build lacks. Older code must
    /// not run on that schema.
    #[error(
        "the database is at schema version {recorded} but this build knows up to {known}: run a newer bentod"
    )]
    SchemaTooNew { recorded: i64, known: i64 },
    /// The single connection mutex was poisoned by a panic.
    #[error("database connection mutex poisoned")]
    MutexPoisoned,
    /// Explicit close requires this to be the final handle to the store.
    #[error("cannot close database while another store handle or operation is active")]
    ConnectionInUse,
    /// A blocking database task was cancelled or panicked.
    #[error("database task failed")]
    Task(#[from] tokio::task::JoinError),
    /// SQLite rejected an operation or stored value.
    #[error("sqlite")]
    Sqlite(#[from] rusqlite::Error),
}

/// The result type returned by store operations.
pub type Result<T> = std::result::Result<T, Error>;

/// The time source of a [`Store`]. Tests use [`Clock::manual`] to move time
/// by hand; nothing else needs more than the system clock.
#[derive(Clone, Default)]
pub enum Clock {
    #[default]
    System,
    Manual(Arc<Mutex<OffsetDateTime>>),
}

impl Clock {
    pub fn manual(start: OffsetDateTime) -> Self {
        Self::Manual(Arc::new(Mutex::new(start)))
    }

    pub fn now(&self) -> OffsetDateTime {
        match self {
            Self::System => OffsetDateTime::now_utc(),
            Self::Manual(at) => *at.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }

    /// Moves a manual clock forward. The system clock ignores it.
    pub fn advance(&self, by: time::Duration) {
        if let Self::Manual(at) = self {
            *at.lock().unwrap_or_else(|e| e.into_inner()) += by;
        }
    }
}

/// The data layer. Every method is safe for concurrent use; the single
/// underlying connection serializes them.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
    clock: Clock,
}

impl Store {
    /// Opens or creates the database, applies the connection pragmas before
    /// the schema, and leaves the connection ready for use.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_clock(path, Clock::System).await
    }

    /// Opens a store on a given clock, for tests of cooldown and expiry.
    pub async fn open_with_clock(path: impl AsRef<Path>, clock: Clock) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let migrate_clock = clock.clone();
        let conn =
            tokio::task::spawn_blocking(move || open_connection(&path, &migrate_clock)).await??;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            clock,
        })
    }

    /// Opens an existing database for reading and nothing else.
    ///
    /// The control plane is the only writer, so a reader must
    /// neither create the file nor migrate it: `bento-monitor` reads the
    /// fleet through this while `bentod serve` runs. The connection is
    /// read-write held to `query_only`, because a `READONLY` connection
    /// cannot map the WAL shared memory when no writer is running.
    pub async fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let conn = tokio::task::spawn_blocking(move || -> Result<Connection> {
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_URI
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let conn = Connection::open_with_flags(&path, flags)?;
            conn.busy_timeout(Duration::from_millis(5000))?;
            conn.pragma_update(None, "query_only", true)?;
            Ok(conn)
        })
        .await??;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            clock: Clock::System,
        })
    }

    /// Closes the database. This must be the last handle, with no
    /// cancelled blocking task still finishing, or it returns
    /// [`Error::ConnectionInUse`].
    pub async fn close(self) -> Result<()> {
        let connection = Arc::try_unwrap(self.conn).map_err(|_| Error::ConnectionInUse)?;
        tokio::task::spawn_blocking(move || {
            let connection = connection.into_inner().map_err(|_| Error::MutexPoisoned)?;
            connection
                .close()
                .map_err(|(_, error)| Error::Sqlite(error))
        })
        .await?
    }

    /// For the callers that need `&mut Connection`: SQLite's backup API
    /// and the migrations.
    async fn with_conn_mut<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().map_err(|_| Error::MutexPoisoned)?;
            f(&mut guard)
        })
        .await?
    }

    async fn with_conn<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn.lock().map_err(|_| Error::MutexPoisoned)?;
            f(&guard)
        })
        .await?
    }

    /// Runs `f` in `BEGIN IMMEDIATE`, holding SQLite's write lock from the
    /// first statement.
    async fn with_tx<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().map_err(|_| Error::MutexPoisoned)?;
            let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = f(&tx)?;
            tx.commit()?;
            Ok(value)
        })
        .await?
    }
}

fn open_connection(path: &Path, clock: &Clock) -> Result<Connection> {
    let mut conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.busy_timeout(Duration::from_millis(5000))?;
    prepare_schema(&mut conn, clock)?;
    Ok(conn)
}

/// Brings a database to the current schema: the baseline creates a new one
/// and leaves an old one alone, then the migrations carry it forward. Open and restore both run it.
pub(crate) fn prepare_schema(conn: &mut Connection, clock: &Clock) -> Result<()> {
    conn.execute_batch(SCHEMA_SQL)?;
    migrate::apply(conn, clock)
}

fn format_time(value: OffsetDateTime) -> rusqlite::Result<String> {
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn parse_time(column: usize, value: &str) -> rusqlite::Result<OffsetDateTime> {
    OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

/// SQLite integers are `i64`. Sizes and counts are `u64` in memory and
/// convert here; a value that does not fit is an error, never a wrap.
pub(crate) fn to_sql_int(value: u64) -> rusqlite::Result<i64> {
    i64::try_from(value).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

/// The read side of [`to_sql_int`]; a negative column is an error.
pub(crate) fn from_sql_int(column: usize, value: i64) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

/// Reads an unsigned column.
pub(crate) fn get_u64(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<u64> {
    from_sql_int(column, row.get(column)?)
}

/// Reads a nullable unsigned column.
pub(crate) fn get_opt_u64(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Option<u64>> {
    row.get::<_, Option<i64>>(column)?
        .map(|value| from_sql_int(column, value))
        .transpose()
}

/// A stored text value this build does not know.
pub(crate) fn bad_text(column: usize, what: &str, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        rusqlite::types::Type::Text,
        format!("unknown {what} {value:?}").into(),
    )
}

fn path_text(path: &Path) -> String {
    path.display().to_string()
}

#[cfg(test)]
mod tests;
