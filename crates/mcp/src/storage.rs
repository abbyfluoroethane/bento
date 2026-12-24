//! The OAuth library's storage contract over Bento's SQLite database.
//!
//! The library decides what the records are and when they change. This
//! file keeps them, and owes the library one thing above all: a `take_*`
//! hands a record to exactly one caller. Every method here is one
//! [`Store::oauth`] call, which is one immediate transaction, so a read and
//! the write that follows it cannot interleave with another request. The
//! library's own conformance suite runs against this type in the tests.
//!
//! A token, a refresh token or a code is stored under its SHA-256, and the
//! copy inside its own record is blanked before the record is written and
//! put back when it is read with the credential in hand. So a row cannot
//! be presented as the credential it describes.
//!
//! There is one window in which a credential is in the database. The
//! library keeps a redeemed code's record until the code would have
//! expired, and that record names the tokens the code produced, so that a
//! second presentation of the code can revoke them (RFC 9700 section
//! 4.1.1). That is a minute, plus the wait for the next sweep. After it
//! the tokens are in no row.
//!
//! Device grants are stored whole: the library looks one up by its user
//! code and needs the device code back. No Bento client may use the device
//! grant, so there are none.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bento_store::{OauthFilter, OauthRecord, OauthTx, Store};
use oauth_as::authorization::{AuthorizationCodeRecord, AuthorizationCodeState};
use oauth_as::client::{Client, ClientId};
use oauth_as::device::{DeviceGrant, DeviceGrantState, normalize_user_code};
use oauth_as::store::{RevocationWindow, Storage, StorageError, WriteOutcome};
use oauth_as::token::{IssuedToken, RefreshTokenRecord};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

pub(crate) const CLIENT: &str = "client";
const DEVICE: &str = "device";
const CODE: &str = "code";
pub(crate) const TOKEN: &str = "token";
pub(crate) const REFRESH: &str = "refresh";
const BARRIER: &str = "barrier";

/// The library's [`Storage`] over a Bento [`Store`].
#[derive(Clone)]
pub struct SqliteStorage {
    store: Store,
}

impl SqliteStorage {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// One transaction over the records, with both error types folded into
    /// the library's. An error is always an error and never an empty
    /// result: the library fails closed on one.
    async fn run<T, F>(&self, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(&OauthTx<'_>) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        self.store
            .oauth(move |tx| Ok(f(tx)))
            .await
            .map_err(|error| StorageError::new(error.to_string()))?
    }
}

/// One app an account has connected: a client that holds a live token or
/// refresh token approved by that account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub client_id: String,
    /// What the client called itself when it registered. It chose the name.
    pub client_name: Option<String>,
    /// Where the client is sent back to, which it cannot choose freely.
    pub redirect_uris: Vec<String>,
    /// When the account first approved it, in seconds since 1970.
    pub connected_at: i64,
}

impl SqliteStorage {
    /// The apps `subject` has connected, oldest first.
    pub async fn grants(&self, subject: &str) -> Result<Vec<Grant>, StorageError> {
        let subject = subject.to_owned();
        self.run(move |tx| {
            let mut first: std::collections::BTreeMap<String, i64> = Default::default();
            for row in tx.list(TOKEN, OauthFilter::Subject(&subject)).map_err(db)? {
                let token: IssuedToken = decode(&row.body, None)?;
                let at = nanos(token.grant_established_at);
                let slot = first
                    .entry(token.client_id.as_str().to_owned())
                    .or_insert(at);
                *slot = (*slot).min(at);
            }
            for row in tx
                .list(REFRESH, OauthFilter::Subject(&subject))
                .map_err(db)?
            {
                let record: RefreshTokenRecord = decode(&row.body, None)?;
                let at = nanos(record.grant_established_at);
                let slot = first
                    .entry(record.client_id.as_str().to_owned())
                    .or_insert(at);
                *slot = (*slot).min(at);
            }
            let mut grants = Vec::new();
            for (client_id, at) in first {
                let client = match tx.get(CLIENT, &client_id).map_err(db)? {
                    Some(row) => Some(decode::<Client>(&row.body, None)?),
                    None => None,
                };
                grants.push(Grant {
                    client_name: client.as_ref().and_then(|c| c.name.clone()),
                    redirect_uris: client.map(|c| c.redirect_uris).unwrap_or_default(),
                    client_id,
                    connected_at: at / 1_000_000_000,
                });
            }
            grants.sort_by_key(|grant| grant.connected_at);
            Ok(grants)
        })
        .await
    }

    /// Ends everything `subject` granted to `client_id`: its tokens, its
    /// refresh tokens and any code in flight. Each grant leaves a barrier,
    /// so a refresh already under way cannot write the grant back. Says
    /// how many records went.
    pub async fn revoke_grants(
        &self,
        subject: &str,
        client_id: &str,
        window: RevocationWindow,
    ) -> Result<u64, StorageError> {
        reject_empty("subject", subject)?;
        reject_empty("client_id", client_id)?;
        let (subject, client_id) = (subject.to_owned(), client_id.to_owned());
        self.run(move |tx| {
            let mut removed = 0;
            let mut families = std::collections::BTreeSet::new();
            for kind in [TOKEN, REFRESH, CODE] {
                for row in tx.list(kind, OauthFilter::Subject(&subject)).map_err(db)? {
                    if row.client.as_deref() != Some(client_id.as_str()) {
                        continue;
                    }
                    match row.family {
                        Some(family) => {
                            families.insert(family);
                        }
                        None => {
                            if tx.take(kind, &row.key).map_err(db)?.is_some() {
                                removed += 1;
                            }
                        }
                    }
                }
            }
            for family in families {
                record_barrier(tx, format!("f:{family}"), window)?;
                removed += tx.delete(TOKEN, OauthFilter::Family(&family)).map_err(db)?;
                removed += tx
                    .delete(REFRESH, OauthFilter::Family(&family))
                    .map_err(db)?;
            }
            Ok(removed)
        })
        .await
    }
}

fn db(error: bento_store::Error) -> StorageError {
    StorageError::new(error.to_string())
}

/// The key a credential is stored under.
pub(crate) fn digest(secret: &str) -> String {
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(secret.as_bytes()) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Nanoseconds since 1970, the unit of the `expires_at` column. A time too
/// far away to fit is the furthest time the column can hold.
pub(crate) fn nanos(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_nanos())
            .map(|n| -n)
            .unwrap_or(i64::MIN),
    }
}

/// The record as JSON, with the credential in `secret` blanked.
fn encode<T: Serialize>(record: &T, secret: Option<&str>) -> Result<String, StorageError> {
    let mut value =
        serde_json::to_value(record).map_err(|error| StorageError::new(error.to_string()))?;
    if let Some(field) = secret {
        match value.get_mut(field) {
            Some(slot) if slot.is_string() => *slot = serde_json::Value::String(String::new()),
            // The library renamed the field. Refuse rather than store the
            // credential in the clear.
            _ => {
                return Err(StorageError::new(format!(
                    "the record has no {field} to keep out of the database"
                )));
            }
        }
    }
    Ok(value.to_string())
}

/// The record a row holds, with the presented credential put back.
pub(crate) fn decode<T: DeserializeOwned>(
    body: &str,
    secret: Option<(&str, &str)>,
) -> Result<T, StorageError> {
    let mut value: serde_json::Value =
        serde_json::from_str(body).map_err(|error| StorageError::new(error.to_string()))?;
    if let Some((field, presented)) = secret
        && let Some(slot) = value.get_mut(field)
    {
        *slot = serde_json::Value::String(presented.to_owned());
    }
    serde_json::from_value(value).map_err(|error| StorageError::new(error.to_string()))
}

fn client_row(client: &Client) -> Result<OauthRecord, StorageError> {
    Ok(OauthRecord {
        kind: CLIENT.to_owned(),
        key: client.client_id.as_str().to_owned(),
        body: encode(client, None)?,
        client: Some(client.client_id.as_str().to_owned()),
        family: None,
        subject: None,
        alt: None,
        expires_at: None,
    })
}

fn device_row(grant: &DeviceGrant) -> Result<OauthRecord, StorageError> {
    Ok(OauthRecord {
        kind: DEVICE.to_owned(),
        key: digest(&grant.device_code),
        body: encode(grant, None)?,
        client: Some(grant.client_id.as_str().to_owned()),
        family: None,
        subject: None,
        alt: Some(normalize_user_code(&grant.user_code)),
        expires_at: Some(nanos(grant.expires_at)),
    })
}

fn code_row(record: &AuthorizationCodeRecord) -> Result<OauthRecord, StorageError> {
    Ok(OauthRecord {
        kind: CODE.to_owned(),
        key: digest(&record.code),
        body: encode(record, Some("code"))?,
        client: Some(record.client_id.as_str().to_owned()),
        family: None,
        subject: Some(record.subject.clone()),
        alt: None,
        expires_at: Some(nanos(record.expires_at)),
    })
}

fn token_row(token: &IssuedToken) -> Result<OauthRecord, StorageError> {
    Ok(OauthRecord {
        kind: TOKEN.to_owned(),
        key: digest(&token.access_token),
        body: encode(token, Some("access_token"))?,
        client: Some(token.client_id.as_str().to_owned()),
        family: token.family_id.clone(),
        subject: token.subject.clone(),
        alt: None,
        expires_at: Some(nanos(token.expires_at)),
    })
}

fn refresh_row(record: &RefreshTokenRecord) -> Result<OauthRecord, StorageError> {
    Ok(OauthRecord {
        kind: REFRESH.to_owned(),
        key: digest(&record.refresh_token),
        body: encode(record, Some("refresh_token"))?,
        client: Some(record.client_id.as_str().to_owned()),
        family: Some(record.family_id.clone()),
        subject: record.subject.clone(),
        alt: None,
        expires_at: record.expires_at.map(nanos),
    })
}

// ----------------------------------------------------------------- barriers
//
// A revocation deletes what exists, and leaves a barrier so that an
// issuance already in flight cannot write the grant back afterwards. A
// barrier is `recorded_at,until` in nanoseconds, under `c:<client>` or
// `f:<family>`.

fn barrier(tx: &OauthTx<'_>, key: &str) -> Result<Option<(i64, i64)>, StorageError> {
    let Some(row) = tx.get(BARRIER, key).map_err(db)? else {
        return Ok(None);
    };
    let parsed = row
        .body
        .split_once(',')
        .and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)));
    parsed
        .map(Some)
        .ok_or_else(|| StorageError::new("a revocation barrier is unreadable"))
}

fn record_barrier(
    tx: &OauthTx<'_>,
    key: String,
    window: RevocationWindow,
) -> Result<(), StorageError> {
    let (mut recorded_at, mut until) = (nanos(window.recorded_at), nanos(window.until));
    if let Some((old_recorded, old_until)) = barrier(tx, &key)? {
        recorded_at = recorded_at.max(old_recorded);
        until = until.max(old_until);
    }
    tx.put(&OauthRecord {
        kind: BARRIER.to_owned(),
        key,
        body: format!("{recorded_at},{until}"),
        client: None,
        family: None,
        subject: None,
        alt: None,
        expires_at: Some(until),
    })
    .map_err(db)
}

/// Whether a grant established at `established` was revoked. A deleted
/// client's barrier covers grants made up to the deletion, and every grant
/// while no client of that name exists. A revoked family is revoked whole.
fn is_revoked(
    tx: &OauthTx<'_>,
    client_id: &ClientId,
    family_id: Option<&str>,
    established: SystemTime,
) -> Result<bool, StorageError> {
    if let Some((recorded_at, _)) = barrier(tx, &format!("c:{}", client_id.as_str()))?
        && (nanos(established) <= recorded_at
            || tx.get(CLIENT, client_id.as_str()).map_err(db)?.is_none())
    {
        return Ok(true);
    }
    match family_id {
        Some(family) => Ok(barrier(tx, &format!("f:{family}"))?.is_some()),
        None => Ok(false),
    }
}

fn reject_empty(what: &str, value: &str) -> Result<(), StorageError> {
    if value.is_empty() {
        return Err(StorageError::new(format!(
            "a revocation needs a non-empty {what}"
        )));
    }
    Ok(())
}

/// Refuses a device grant whose user code another grant already holds.
/// Repointing the code would aim a person's typed code at another grant.
fn check_user_code(tx: &OauthTx<'_>, row: &OauthRecord) -> Result<(), StorageError> {
    let alt = row.alt.as_deref().unwrap_or_default();
    match tx.get_by_alt(DEVICE, alt).map_err(db)? {
        Some(owner) if owner.key != row.key => Err(StorageError::new(
            "user code is already indexed for a different device_code",
        )),
        _ => Ok(()),
    }
}

impl Storage for SqliteStorage {
    async fn get_client(&self, client_id: &ClientId) -> Result<Option<Arc<Client>>, StorageError> {
        let key = client_id.as_str().to_owned();
        self.run(move |tx| match tx.get(CLIENT, &key).map_err(db)? {
            Some(row) => Ok(Some(Arc::new(decode(&row.body, None)?))),
            None => Ok(None),
        })
        .await
    }

    async fn put_client(&self, client: Client) -> Result<(), StorageError> {
        let row = client_row(&client)?;
        self.run(move |tx| tx.put(&row).map_err(db)).await
    }

    async fn compare_and_swap_client(
        &self,
        expected: &Client,
        updated: Client,
    ) -> Result<bool, StorageError> {
        let expected = expected.clone();
        let row = client_row(&updated)?;
        self.run(move |tx| {
            let Some(current) = tx.get(CLIENT, &row.key).map_err(db)? else {
                return Ok(false);
            };
            if decode::<Client>(&current.body, None)? != expected {
                return Ok(false);
            }
            tx.put(&row).map_err(db)?;
            Ok(true)
        })
        .await
    }

    async fn delete_client(
        &self,
        client_id: &ClientId,
        window: RevocationWindow,
    ) -> Result<bool, StorageError> {
        reject_empty("client_id", client_id.as_str())?;
        let id = client_id.as_str().to_owned();
        self.run(move |tx| {
            let existed = tx.take(CLIENT, &id).map_err(db)?.is_some();
            record_barrier(tx, format!("c:{id}"), window)?;
            for kind in [TOKEN, REFRESH, CODE, DEVICE] {
                tx.delete(kind, OauthFilter::Client(&id)).map_err(db)?;
            }
            Ok(existed)
        })
        .await
    }

    async fn put_device_grant(&self, grant: DeviceGrant) -> Result<(), StorageError> {
        let row = device_row(&grant)?;
        self.run(move |tx| {
            check_user_code(tx, &row)?;
            tx.put(&row).map_err(db)
        })
        .await
    }

    async fn get_device_grant(
        &self,
        device_code: &str,
    ) -> Result<Option<DeviceGrant>, StorageError> {
        let key = digest(device_code);
        self.run(move |tx| match tx.get(DEVICE, &key).map_err(db)? {
            Some(row) => Ok(Some(decode(&row.body, None)?)),
            None => Ok(None),
        })
        .await
    }

    async fn find_device_grant_by_user_code(
        &self,
        normalized_user_code: &str,
    ) -> Result<Option<DeviceGrant>, StorageError> {
        let alt = normalized_user_code.to_owned();
        self.run(move |tx| match tx.get_by_alt(DEVICE, &alt).map_err(db)? {
            Some(row) => Ok(Some(decode(&row.body, None)?)),
            None => Ok(None),
        })
        .await
    }

    async fn take_device_grant(
        &self,
        device_code: &str,
    ) -> Result<Option<DeviceGrant>, StorageError> {
        let key = digest(device_code);
        self.run(move |tx| match tx.take(DEVICE, &key).map_err(db)? {
            Some(row) => Ok(Some(decode(&row.body, None)?)),
            None => Ok(None),
        })
        .await
    }

    async fn compare_and_swap_device_grant(
        &self,
        expected: &DeviceGrantState,
        updated: DeviceGrant,
    ) -> Result<bool, StorageError> {
        let expected = expected.clone();
        let row = device_row(&updated)?;
        self.run(move |tx| {
            let Some(current) = tx.get(DEVICE, &row.key).map_err(db)? else {
                return Ok(false);
            };
            if decode::<DeviceGrant>(&current.body, None)?.state != expected {
                return Ok(false);
            }
            check_user_code(tx, &row)?;
            tx.put(&row).map_err(db)?;
            Ok(true)
        })
        .await
    }

    async fn put_authorization_code(
        &self,
        record: AuthorizationCodeRecord,
    ) -> Result<(), StorageError> {
        let row = code_row(&record)?;
        self.run(move |tx| tx.put(&row).map_err(db)).await
    }

    async fn compare_and_swap_authorization_code(
        &self,
        expected: &AuthorizationCodeState,
        updated: AuthorizationCodeRecord,
    ) -> Result<bool, StorageError> {
        let expected = expected.clone();
        let row = code_row(&updated)?;
        let code = updated.code.clone();
        self.run(move |tx| {
            let Some(current) = tx.get(CODE, &row.key).map_err(db)? else {
                return Ok(false);
            };
            let current: AuthorizationCodeRecord = decode(&current.body, Some(("code", &code)))?;
            if current.state != expected {
                return Ok(false);
            }
            tx.put(&row).map_err(db)?;
            Ok(true)
        })
        .await
    }

    async fn take_authorization_code(
        &self,
        code: &str,
    ) -> Result<Option<AuthorizationCodeRecord>, StorageError> {
        let code = code.to_owned();
        self.run(move |tx| match tx.take(CODE, &digest(&code)).map_err(db)? {
            Some(row) => Ok(Some(decode(&row.body, Some(("code", &code)))?)),
            None => Ok(None),
        })
        .await
    }

    async fn put_token(&self, token: IssuedToken) -> Result<WriteOutcome, StorageError> {
        let row = token_row(&token)?;
        self.run(move |tx| {
            if is_revoked(
                tx,
                &token.client_id,
                token.family_id.as_deref(),
                token.grant_established_at,
            )? {
                return Ok(WriteOutcome::RefusedRevoked);
            }
            tx.put(&row).map_err(db)?;
            Ok(WriteOutcome::Applied)
        })
        .await
    }

    async fn get_token(
        &self,
        access_token: &str,
    ) -> Result<Option<Arc<IssuedToken>>, StorageError> {
        let token = access_token.to_owned();
        self.run(
            move |tx| match tx.get(TOKEN, &digest(&token)).map_err(db)? {
                Some(row) => Ok(Some(Arc::new(decode(
                    &row.body,
                    Some(("access_token", &token)),
                )?))),
                None => Ok(None),
            },
        )
        .await
    }

    async fn delete_token(&self, access_token: &str) -> Result<(), StorageError> {
        let key = digest(access_token);
        self.run(move |tx| tx.take(TOKEN, &key).map(|_| ()).map_err(db))
            .await
    }

    async fn put_refresh_token(
        &self,
        record: RefreshTokenRecord,
    ) -> Result<WriteOutcome, StorageError> {
        let row = refresh_row(&record)?;
        self.run(move |tx| {
            if is_revoked(
                tx,
                &record.client_id,
                Some(&record.family_id),
                record.grant_established_at,
            )? {
                return Ok(WriteOutcome::RefusedRevoked);
            }
            tx.put(&row).map_err(db)?;
            Ok(WriteOutcome::Applied)
        })
        .await
    }

    async fn get_refresh_token(
        &self,
        refresh_token: &str,
    ) -> Result<Option<Arc<RefreshTokenRecord>>, StorageError> {
        let token = refresh_token.to_owned();
        self.run(
            move |tx| match tx.get(REFRESH, &digest(&token)).map_err(db)? {
                Some(row) => Ok(Some(Arc::new(decode(
                    &row.body,
                    Some(("refresh_token", &token)),
                )?))),
                None => Ok(None),
            },
        )
        .await
    }

    async fn rotate_refresh_token(
        &self,
        expected: &RefreshTokenRecord,
        spent: &RefreshTokenRecord,
        access: &IssuedToken,
        next: Option<&RefreshTokenRecord>,
    ) -> Result<bool, StorageError> {
        let expected = expected.clone();
        let spent_row = refresh_row(spent)?;
        let access_row = token_row(access)?;
        let next_row = next.map(refresh_row).transpose()?;
        self.run(move |tx| {
            let live = match tx
                .get(REFRESH, &digest(&expected.refresh_token))
                .map_err(db)?
            {
                Some(row) => Some(decode::<RefreshTokenRecord>(
                    &row.body,
                    Some(("refresh_token", &expected.refresh_token)),
                )?),
                None => None,
            };
            if live.as_ref() != Some(&expected)
                || is_revoked(
                    tx,
                    &expected.client_id,
                    Some(&expected.family_id),
                    expected.grant_established_at,
                )?
            {
                return Ok(false);
            }
            tx.put(&spent_row).map_err(db)?;
            tx.put(&access_row).map_err(db)?;
            if let Some(next_row) = &next_row {
                tx.put(next_row).map_err(db)?;
            }
            Ok(true)
        })
        .await
    }

    async fn take_refresh_token(
        &self,
        refresh_token: &str,
    ) -> Result<Option<RefreshTokenRecord>, StorageError> {
        let token = refresh_token.to_owned();
        self.run(
            move |tx| match tx.take(REFRESH, &digest(&token)).map_err(db)? {
                Some(row) => Ok(Some(decode(&row.body, Some(("refresh_token", &token)))?)),
                None => Ok(None),
            },
        )
        .await
    }

    async fn revoke_token_family(
        &self,
        family_id: &str,
        window: RevocationWindow,
    ) -> Result<u64, StorageError> {
        reject_empty("family_id", family_id)?;
        let family = family_id.to_owned();
        self.run(move |tx| {
            record_barrier(tx, format!("f:{family}"), window)?;
            let tokens = tx.delete(TOKEN, OauthFilter::Family(&family)).map_err(db)?;
            let refresh = tx
                .delete(REFRESH, OauthFilter::Family(&family))
                .map_err(db)?;
            Ok(tokens + refresh)
        })
        .await
    }

    async fn sweep_expired(&self, now: SystemTime) -> Result<u64, StorageError> {
        let now = nanos(now);
        self.run(move |tx| {
            let mut removed = 0;
            for kind in [DEVICE, CODE, TOKEN, REFRESH, BARRIER] {
                removed += tx.delete(kind, OauthFilter::ExpiredBy(now)).map_err(db)?;
            }
            Ok(removed)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn fresh() -> (tempfile::TempDir, SqliteStorage) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("bento.db")).await.unwrap();
        (dir, SqliteStorage::new(store))
    }

    /// The library's own checks of the storage contract, against the real
    /// database. They include the races a `take_*` must survive.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_storage_passes_the_librarys_conformance_suite() {
        use oauth_as::storage_conformance::StorageConformance;

        // Each check wants an empty store. The directories are kept until
        // the end so that no database is deleted under a running check.
        let dirs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let violations = StorageConformance::new(|| {
            let dirs = dirs.clone();
            async move {
                let (dir, storage) = fresh().await;
                dirs.lock().unwrap().push(dir);
                storage
            }
        })
        .with_spawn(|task| {
            tokio::spawn(task);
        })
        .run()
        .await;
        assert!(violations.is_empty(), "{violations:#?}");
    }

    #[test]
    fn a_time_becomes_nanoseconds_on_either_side_of_1970() {
        use std::time::Duration;
        assert_eq!(nanos(UNIX_EPOCH), 0);
        assert_eq!(nanos(UNIX_EPOCH + Duration::from_nanos(7)), 7);
        assert_eq!(nanos(UNIX_EPOCH - Duration::from_secs(1)), -1_000_000_000);
    }
}
