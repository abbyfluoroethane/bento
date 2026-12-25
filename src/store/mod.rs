//! The SQLite database: the one record of users, VMs, and machines.
//!
//! Calls are synchronous. A query takes microseconds, and `block_in_place`
//! keeps the runtime moving when another process holds the write lock.

mod fleet;
mod vms;

use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use rusqlite::{
    Connection, OptionalExtension, Params, Row, Transaction, TransactionBehavior, params,
};

pub use fleet::{HostReport, ImageStatus};
pub use vms::{NewVm, Policy, Share, Usage};

use crate::error::{Context, Result, bail, not_found, refuse};
use crate::net;
use crate::types::{Prefix, Time, User, UserId};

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

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let open = || -> Result<Connection> {
            // `proxy` and `sshd` can be the first to start.
            if let Some(directory) = path.parent() {
                std::fs::create_dir_all(directory)?;
            }
            let mut conn = Connection::open(path)?;
            conn.busy_timeout(Duration::from_secs(5))?;
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "foreign_keys", true)?;
            prepare(&mut conn)?;
            Ok(conn)
        };
        let conn = open().with_context(|| format!("open database {}", path.display()))?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn with<T>(&self, work: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        tokio::task::block_in_place(|| {
            work(&mut self.conn.lock().unwrap_or_else(PoisonError::into_inner))
        })
    }

    fn tx<T>(&self, work: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        self.with(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = work(&tx)?;
            tx.commit()?;
            Ok(value)
        })
    }

    fn run(&self, sql: &str, params: impl Params) -> Result<usize> {
        self.with(|conn| Ok(conn.prepare_cached(sql)?.execute(params)?))
    }

    fn one<T>(&self, sql: &str, params: impl Params, read: ReadRow<T>) -> Result<Option<T>> {
        self.with(|conn| one(conn, sql, params, read))
    }

    fn all<T>(&self, sql: &str, params: impl Params, read: ReadRow<T>) -> Result<Vec<T>> {
        self.with(|conn| all(conn, sql, params, read))
    }

    /// Writes a consistent copy, with everything still in the write-ahead log.
    pub fn dump(&self, destination: &Path) -> Result<()> {
        if destination.exists() {
            bail!("{} already exists", destination.display());
        }
        self.with(|conn| {
            conn.backup("main", destination, None)
                .with_context(|| format!("copy the database to {}", destination.display()))
        })
    }
}

type ReadRow<T> = fn(&Row<'_>) -> rusqlite::Result<T>;

fn one<T>(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    read: ReadRow<T>,
) -> Result<Option<T>> {
    Ok(conn.prepare_cached(sql)?.query_row(params, read).optional()?)
}

fn all<T>(conn: &Connection, sql: &str, params: impl Params, read: ReadRow<T>) -> Result<Vec<T>> {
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
        return Ok(tx.commit()?);
    }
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
    Ok(tx.commit()?)
}

// ---------------------------------------------------------------- users

const USER: &str = "SELECT id, name, email, subnet, created_at FROM users";

fn read_user(row: &Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        name: row.get(1)?,
        email: row.get(2)?,
        subnet: row.get(3)?,
        created_at: row.get(4)?,
    })
}

impl Store {
    pub fn user(&self, id: UserId) -> Result<User> {
        self.one(&format!("{USER} WHERE id = ?"), [id], read_user)?.ok_or_else(not_found)
    }

    pub fn user_named(&self, name: &str) -> Result<User> {
        self.one(&format!("{USER} WHERE name = ?"), [name], read_user)?
            .ok_or_else(|| refuse(404, format!("no user named {name}")))
    }

    pub fn user_with_subject(&self, subject: &str) -> Result<Option<User>> {
        self.one(&format!("{USER} WHERE oidc_subject = ?"), [subject], read_user)
    }

    pub fn users(&self) -> Result<Vec<User>> {
        self.all(&format!("{USER} ORDER BY name"), [], read_user)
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
            Ok(tx.query_row(&format!("{USER} WHERE oidc_subject = ?"), [subject], read_user)?)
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

const SSH_KEY: &str = "SELECT id, fingerprint, comment, public_key, created_at FROM ssh_keys";

fn read_key(row: &Row<'_>) -> rusqlite::Result<SshKey> {
    Ok(SshKey {
        id: row.get(0)?,
        fingerprint: row.get(1)?,
        comment: row.get(2)?,
        public_key: row.get(3)?,
        created_at: row.get(4)?,
    })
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
    Ok(Pairing {
        id: row.get("id")?,
        public_key: row.get("public_key")?,
        fingerprint: row.get("fingerprint")?,
        comment: row.get("comment")?,
        expires_at: row.get("expires_at")?,
        linked_user: row.get("linked_user_id")?,
    })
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
    Ok(tx.query_row(&format!("{SSH_KEY} WHERE fingerprint = ?"), [fingerprint], read_key)?)
}

impl Store {
    pub fn ssh_keys(&self, user: UserId) -> Result<Vec<SshKey>> {
        self.all(&format!("{SSH_KEY} WHERE user_id = ? ORDER BY id"), [user], read_key)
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
        let sql = format!("{USER} WHERE id = (SELECT user_id FROM ssh_keys WHERE fingerprint = ?)");
        self.one(&sql, [fingerprint], read_user)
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
        let sql = format!("{USER} WHERE id = (SELECT linked_user_id FROM pairings WHERE id = ?)");
        self.one(&sql, [id], read_user)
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
        self.run("UPDATE controller_lease SET holder_id = NULL, expires_at = NULL", []).map(drop)
    }

    pub fn release_lease(&self, holder: &str) -> Result<()> {
        let sql =
            "UPDATE controller_lease SET holder_id = NULL, expires_at = NULL WHERE holder_id = ?";
        self.run(sql, [holder]).map(drop)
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
    Ok(OauthRecord {
        key: row.get("key")?,
        body: row.get("body")?,
        client: row.get("client")?,
        family: row.get("family")?,
        subject: row.get("subject")?,
        expires_at: None,
    })
}

impl Store {
    pub fn put_oauth(&self, kind: &str, record: &OauthRecord) -> Result<()> {
        self.run(
            "INSERT OR REPLACE INTO oauth_records (kind, key, body, client, family, subject, expires_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                kind,
                record.key,
                record.body,
                record.client,
                record.family,
                record.subject,
                record.expires_at.map(nanos)
            ],
        )
        .map(drop)
    }

    pub fn oauth(&self, kind: &str, key: &str) -> Result<Option<OauthRecord>> {
        let sql = "SELECT * FROM oauth_records WHERE kind = ? AND key = ? \
                   AND (expires_at IS NULL OR expires_at > ?)";
        self.one(sql, params![kind, key, nanos(Time::now())], read_oauth)
    }

    /// Reads a record and deletes it, so that nobody can use it twice.
    pub fn take_oauth(&self, kind: &str, key: &str) -> Result<Option<OauthRecord>> {
        let sql = "DELETE FROM oauth_records WHERE kind = ? AND key = ? \
                   AND (expires_at IS NULL OR expires_at > ?) RETURNING *";
        self.one(sql, params![kind, key, nanos(Time::now())], read_oauth)
    }

    pub fn oauth_of(&self, kind: &str, subject: &str) -> Result<Vec<OauthRecord>> {
        let sql = "SELECT * FROM oauth_records WHERE kind = ? AND subject = ? \
                   AND (expires_at IS NULL OR expires_at > ?)";
        self.all(sql, params![kind, subject, nanos(Time::now())], read_oauth)
    }

    /// Revokes every credential that came from one sign-in.
    pub fn revoke_family(&self, family: &str) -> Result<usize> {
        self.run("DELETE FROM oauth_records WHERE family = ?", [family])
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
