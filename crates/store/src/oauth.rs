//! Storage for the OAuth server behind the MCP endpoint.
//!
//! The OAuth library defines the records and the rules for changing them.
//! This module only gives it rows to keep them in, and one promise: every
//! call to [`Store::oauth`] runs in one immediate transaction, so a read
//! followed by a write inside it cannot interleave with another caller.
//! That is what makes "take this code exactly once" true.

use rusqlite::{OptionalExtension, Transaction, params};

use crate::{Result, Store};

/// One stored record. `kind` and `key` identify it. `body` is opaque here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OauthRecord {
    pub kind: String,
    pub key: String,
    pub body: String,
    /// The OAuth client the record belongs to, if it belongs to one.
    pub client: Option<String>,
    /// The grant the record descends from, for tokens and refresh tokens.
    pub family: Option<String>,
    /// The account that approved it.
    pub subject: Option<String>,
    /// A second lookup key, unique within a kind.
    pub alt: Option<String>,
    /// Nanoseconds since 1970, or `None` when the record does not expire.
    pub expires_at: Option<i64>,
}

/// Which records of one kind a call applies to.
#[derive(Debug, Clone, Copy)]
pub enum OauthFilter<'a> {
    All,
    Client(&'a str),
    Family(&'a str),
    Subject(&'a str),
    /// Records whose expiry is at or before this time.
    ExpiredBy(i64),
}

/// The handle a [`Store::oauth`] closure works through.
pub struct OauthTx<'a> {
    tx: &'a Transaction<'a>,
}

const COLUMNS: &str = "kind, key, body, client, family, subject, alt, expires_at";

fn scan(row: &rusqlite::Row<'_>) -> rusqlite::Result<OauthRecord> {
    Ok(OauthRecord {
        kind: row.get(0)?,
        key: row.get(1)?,
        body: row.get(2)?,
        client: row.get(3)?,
        family: row.get(4)?,
        subject: row.get(5)?,
        alt: row.get(6)?,
        expires_at: row.get(7)?,
    })
}

/// The `WHERE` tail for a filter, and its one parameter if it has one.
fn clause(filter: OauthFilter<'_>) -> (&'static str, Option<rusqlite::types::Value>) {
    use rusqlite::types::Value;
    match filter {
        OauthFilter::All => ("", None),
        OauthFilter::Client(v) => (" AND client = ?2", Some(Value::Text(v.to_owned()))),
        OauthFilter::Family(v) => (" AND family = ?2", Some(Value::Text(v.to_owned()))),
        OauthFilter::Subject(v) => (" AND subject = ?2", Some(Value::Text(v.to_owned()))),
        OauthFilter::ExpiredBy(at) => (
            " AND expires_at IS NOT NULL AND expires_at <= ?2",
            Some(Value::Integer(at)),
        ),
    }
}

impl OauthTx<'_> {
    pub fn get(&self, kind: &str, key: &str) -> Result<Option<OauthRecord>> {
        Ok(self
            .tx
            .query_row(
                &format!("SELECT {COLUMNS} FROM oauth_records WHERE kind = ?1 AND key = ?2"),
                params![kind, key],
                scan,
            )
            .optional()?)
    }

    pub fn get_by_alt(&self, kind: &str, alt: &str) -> Result<Option<OauthRecord>> {
        Ok(self
            .tx
            .query_row(
                &format!("SELECT {COLUMNS} FROM oauth_records WHERE kind = ?1 AND alt = ?2"),
                params![kind, alt],
                scan,
            )
            .optional()?)
    }

    /// Writes the record, replacing one with the same kind and key. A
    /// second key another record of the kind already holds is an error:
    /// `INSERT OR REPLACE` would delete that other record instead.
    pub fn put(&self, record: &OauthRecord) -> Result<()> {
        self.tx.execute(
            &format!(
                "INSERT INTO oauth_records ({COLUMNS}) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                 ON CONFLICT (kind, key) DO UPDATE SET body = excluded.body, \
                 client = excluded.client, family = excluded.family, \
                 subject = excluded.subject, alt = excluded.alt, \
                 expires_at = excluded.expires_at"
            ),
            params![
                record.kind,
                record.key,
                record.body,
                record.client,
                record.family,
                record.subject,
                record.alt,
                record.expires_at
            ],
        )?;
        Ok(())
    }

    /// Removes the record and returns it, in one statement.
    pub fn take(&self, kind: &str, key: &str) -> Result<Option<OauthRecord>> {
        Ok(self
            .tx
            .query_row(
                &format!(
                    "DELETE FROM oauth_records WHERE kind = ?1 AND key = ?2 RETURNING {COLUMNS}"
                ),
                params![kind, key],
                scan,
            )
            .optional()?)
    }

    pub fn list(&self, kind: &str, filter: OauthFilter<'_>) -> Result<Vec<OauthRecord>> {
        let (tail, value) = clause(filter);
        let sql = format!("SELECT {COLUMNS} FROM oauth_records WHERE kind = ?1{tail} ORDER BY key");
        let mut statement = self.tx.prepare(&sql)?;
        let rows = match value {
            Some(value) => statement.query_map(params![kind, value], scan)?,
            None => statement.query_map(params![kind], scan)?,
        };
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Removes every matching record and says how many there were.
    pub fn delete(&self, kind: &str, filter: OauthFilter<'_>) -> Result<u64> {
        let (tail, value) = clause(filter);
        let sql = format!("DELETE FROM oauth_records WHERE kind = ?1{tail}");
        let changed = match value {
            Some(value) => self.tx.execute(&sql, params![kind, value])?,
            None => self.tx.execute(&sql, params![kind])?,
        };
        Ok(changed as u64)
    }
}

impl Store {
    /// Runs `f` against the OAuth records in one immediate transaction.
    /// The transaction commits when `f` returns `Ok`, and changes nothing
    /// when it returns an error.
    pub async fn oauth<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&OauthTx<'_>) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        self.with_tx(move |tx| f(&OauthTx { tx })).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(kind: &str, key: &str) -> OauthRecord {
        OauthRecord {
            kind: kind.to_owned(),
            key: key.to_owned(),
            body: format!("{{\"k\":\"{key}\"}}"),
            client: Some("client-a".to_owned()),
            family: Some("family-1".to_owned()),
            subject: Some("7".to_owned()),
            alt: None,
            expires_at: Some(100),
        }
    }

    async fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("bento.db")).await.unwrap();
        (dir, store)
    }

    #[tokio::test]
    async fn a_record_is_written_read_replaced_and_taken_once() {
        let (_dir, store) = store().await;
        store
            .oauth(|tx| {
                tx.put(&record("token", "a"))?;
                assert_eq!(tx.get("token", "a")?, Some(record("token", "a")));
                // The same key under another kind is another record.
                assert_eq!(tx.get("code", "a")?, None);
                let mut changed = record("token", "a");
                changed.body = "{}".to_owned();
                tx.put(&changed)?;
                assert_eq!(tx.get("token", "a")?.unwrap().body, "{}");
                assert!(tx.take("token", "a")?.is_some());
                assert!(tx.take("token", "a")?.is_none());
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn filters_select_by_client_family_subject_and_expiry() {
        let (_dir, store) = store().await;
        store
            .oauth(|tx| {
                tx.put(&record("token", "a"))?;
                let mut other = record("token", "b");
                other.client = Some("client-b".to_owned());
                other.family = Some("family-2".to_owned());
                other.subject = Some("8".to_owned());
                other.expires_at = None;
                tx.put(&other)?;
                tx.put(&record("refresh", "c"))?;

                let keys = |filter| -> Result<Vec<String>> {
                    Ok(tx
                        .list("token", filter)?
                        .into_iter()
                        .map(|r| r.key)
                        .collect())
                };
                assert_eq!(keys(OauthFilter::All)?, ["a", "b"]);
                assert_eq!(keys(OauthFilter::Client("client-b"))?, ["b"]);
                assert_eq!(keys(OauthFilter::Family("family-1"))?, ["a"]);
                assert_eq!(keys(OauthFilter::Subject("8"))?, ["b"]);
                // A record that never expires is never swept.
                assert_eq!(keys(OauthFilter::ExpiredBy(99))?, Vec::<String>::new());
                assert_eq!(keys(OauthFilter::ExpiredBy(100))?, ["a"]);
                assert_eq!(tx.delete("token", OauthFilter::ExpiredBy(i64::MAX))?, 1);
                assert_eq!(keys(OauthFilter::All)?, ["b"]);
                // Another kind is untouched.
                assert_eq!(tx.list("refresh", OauthFilter::All)?.len(), 1);
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_second_key_is_unique_within_a_kind() {
        let (_dir, store) = store().await;
        let result = store
            .oauth(|tx| {
                let mut first = record("device", "a");
                first.alt = Some("WDJB".to_owned());
                tx.put(&first)?;
                assert_eq!(tx.get_by_alt("device", "WDJB")?.unwrap().key, "a");
                let mut second = record("device", "b");
                second.alt = Some("WDJB".to_owned());
                tx.put(&second)
            })
            .await;
        // The clash is an error, and the failed call left nothing behind.
        assert!(result.is_err());
        let left = store
            .oauth(|tx| tx.list("device", OauthFilter::All))
            .await
            .unwrap();
        assert!(left.is_empty());
    }
}
