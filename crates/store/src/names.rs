use std::time::Duration;

use bento_types::{ReleasedName, UserId};
use rusqlite::{OptionalExtension, Transaction, params};
use time::OffsetDateTime;

use crate::{Error, Result, Store, format_time, parse_time};

/// What holds a name right now (SPEC 10.2).
#[derive(Debug, PartialEq, Eq)]
enum NameState {
    /// A live instance holds it, and nobody can take it.
    Live,
    /// No instance holds it and no release record exists.
    Free,
    /// Released by `previous_owner`. The record stays after the cooldown
    /// ends; the timestamp decides.
    Released {
        previous_owner: UserId,
        released_at: OffsetDateTime,
    },
}

impl NameState {
    /// Whether `user` may take `name` now. The previous owner may retake a
    /// released name at once; anyone else waits out the cooldown.
    fn claimable_by(
        &self,
        name: &str,
        user: UserId,
        now: OffsetDateTime,
        cooldown: Duration,
    ) -> Result<()> {
        match self {
            Self::Live => Err(Error::NameTaken),
            Self::Free => Ok(()),
            Self::Released { previous_owner, .. } if *previous_owner == user => Ok(()),
            Self::Released { released_at, .. } => {
                match remaining_cooldown(*released_at, now, cooldown) {
                    Some(remaining) => Err(Error::NameCooldown {
                        name: name.to_string(),
                        remaining,
                    }),
                    None => Ok(()),
                }
            }
        }
    }

    fn read(tx: &Transaction<'_>, name: &str) -> Result<Self> {
        let live = tx
            .query_row("SELECT 1 FROM instances WHERE name = ?", [name], |_| Ok(()))
            .optional()?
            .is_some();
        if live {
            return Ok(Self::Live);
        }
        let release = tx
            .query_row(
                "SELECT previous_owner_id, released_at FROM released_names WHERE name = ?",
                [name],
                |row| Ok((row.get::<_, UserId>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        match release {
            None => Ok(Self::Free),
            Some((previous_owner, released_at)) => Ok(Self::Released {
                previous_owner,
                released_at: parse_time(1, &released_at)?,
            }),
        }
    }
}

impl Store {
    /// Checks whether a user may take a name (SPEC 10.2). The error carries
    /// the remaining cooldown for the CLI message (SPEC 18.1). The check is
    /// advisory: create and rename repeat it in their own transactions.
    pub async fn claim_name(
        &self,
        name: impl Into<String>,
        user_id: UserId,
        cooldown: Duration,
    ) -> Result<()> {
        let name = name.into();
        let clock = self.clock.clone();
        self.with_tx(move |tx| claim_name_tx(tx, &name, user_id, cooldown, clock.now()))
            .await
    }

    /// A name's release record, which stays after the cooldown ends
    /// (SPEC 16.1).
    pub async fn released_name(&self, name: impl Into<String>) -> Result<ReleasedName> {
        let name = name.into();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT name, previous_owner_id, released_at FROM released_names WHERE name = ?",
                [name],
                scan_released_name,
            )
            .optional()?
            .ok_or(Error::NotFound)
        })
        .await
    }
}

pub(crate) fn claim_name_tx(
    tx: &Transaction<'_>,
    name: &str,
    user_id: UserId,
    cooldown: Duration,
    now: OffsetDateTime,
) -> Result<()> {
    NameState::read(tx, name)?.claimable_by(name, user_id, now, cooldown)
}

/// Records a release from delete or rename. A second release of the same
/// name replaces the row, so the cooldown restarts (SPEC 10.2).
pub(crate) fn release_name_tx(
    tx: &Transaction<'_>,
    name: &str,
    previous_owner_id: UserId,
    now: OffsetDateTime,
) -> Result<()> {
    tx.execute(
        "INSERT INTO released_names (name, previous_owner_id, released_at) VALUES (?, ?, ?) \
         ON CONFLICT(name) DO UPDATE SET \
            previous_owner_id = excluded.previous_owner_id, \
            released_at = excluded.released_at",
        params![name, previous_owner_id, format_time(now)?],
    )?;
    Ok(())
}

fn remaining_cooldown(
    released_at: OffsetDateTime,
    now: OffsetDateTime,
    cooldown: Duration,
) -> Option<Duration> {
    let remaining_nanos = cooldown.as_nanos() as i128 - (now - released_at).whole_nanoseconds();
    if remaining_nanos <= 0 {
        return None;
    }
    let seconds = u64::try_from(remaining_nanos / 1_000_000_000).ok()?;
    let nanos = u32::try_from(remaining_nanos % 1_000_000_000).ok()?;
    Some(Duration::new(seconds, nanos))
}

fn scan_released_name(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReleasedName> {
    let released: String = row.get(2)?;
    Ok(ReleasedName {
        name: row.get(0)?,
        previous_owner_id: row.get(1)?,
        released_at: parse_time(2, &released)?,
    })
}

#[cfg(test)]
mod state_tests {
    use time::macros::datetime;

    use super::*;

    const NOW: OffsetDateTime = datetime!(2026-01-02 0:00 UTC);
    const COOLDOWN: Duration = Duration::from_secs(3600);

    fn released(owner: i64, ago: Duration) -> NameState {
        NameState::Released {
            previous_owner: UserId(owner),
            released_at: NOW - ago,
        }
    }

    #[test]
    fn a_name_is_claimable_by_the_rule_of_its_state() {
        let alice = UserId(1);
        let free = |state: NameState| state.claimable_by("web", alice, NOW, COOLDOWN);
        assert!(free(NameState::Free).is_ok());
        assert!(matches!(free(NameState::Live), Err(Error::NameTaken)));
        // The previous owner retakes it at once.
        assert!(free(released(1, Duration::ZERO)).is_ok());
        // Another user waits out the rest of the cooldown.
        let Err(Error::NameCooldown { remaining, .. }) =
            free(released(2, Duration::from_secs(600)))
        else {
            panic!("a fresh release is in cooldown");
        };
        assert_eq!(remaining, Duration::from_secs(3000));
        // At exactly the cooldown the name is free.
        assert!(free(released(2, COOLDOWN)).is_ok());
    }
}

#[cfg(test)]
mod tests {
    use bento_types::{Capacity, InstanceId};
    use std::time::Duration;

    use time::Duration as TimeDuration;

    use crate::Error;
    use crate::tests::{
        new_test_store, new_test_store_with_clock, seed_store, test_clock, test_instance,
        test_range,
    };

    const COOLDOWN: Duration = Duration::from_secs(24 * 60 * 60);

    #[tokio::test]
    async fn claim_name_covers_all_cooldown_rules() {
        let cases = [
            ("rule 1: previous owner retakes at once", 0, false, None),
            (
                "rule 2: another user inside cooldown is refused",
                1,
                true,
                Some(Duration::from_secs(23 * 60 * 60)),
            ),
            (
                "rule 3: another user after cooldown succeeds",
                24,
                true,
                None,
            ),
        ];
        for (case, advance_hours, use_other, expected_remaining) in cases {
            let clock = test_clock();
            let store = new_test_store_with_clock(clock.clone()).await;
            let (owner, host) = seed_store(&store).await;
            let other = store
                .register_user("bob", "bob@example.org", None, test_range())
                .await
                .unwrap();
            store
                .create_instance(
                    test_instance(1, "web", &owner, &host),
                    COOLDOWN,
                    Capacity::unbounded(),
                )
                .await
                .unwrap();
            store
                .delete_instance(InstanceId::from_u128(1))
                .await
                .unwrap();
            clock.advance(TimeDuration::hours(advance_hours));
            let claimant = if use_other { other.id } else { owner.id };
            let result = store.claim_name("web", claimant, COOLDOWN).await;
            match expected_remaining {
                None => assert!(result.is_ok(), "{case}: {result:?}"),
                Some(expected) => match result.unwrap_err() {
                    Error::NameCooldown { name, remaining } => {
                        assert_eq!(name, "web", "{case}");
                        assert_eq!(remaining, expected, "{case}");
                    }
                    error => panic!("{case}: got {error}, want NameCooldown"),
                },
            }
        }
    }

    #[tokio::test]
    async fn claim_name_live_instance() {
        let store = new_test_store().await;
        let (owner, host) = seed_store(&store).await;
        store
            .create_instance(
                test_instance(1, "web", &owner, &host),
                COOLDOWN,
                Capacity::unbounded(),
            )
            .await
            .unwrap();
        assert!(matches!(
            store.claim_name("web", owner.id, COOLDOWN).await,
            Err(Error::NameTaken)
        ));
    }

    #[tokio::test]
    async fn released_name_row_kept_after_expiry() {
        let clock = test_clock();
        let store = new_test_store_with_clock(clock.clone()).await;
        let (owner, host) = seed_store(&store).await;
        let other = store
            .register_user("bob", "bob@example.org", None, test_range())
            .await
            .unwrap();
        store
            .create_instance(
                test_instance(1, "web", &owner, &host),
                COOLDOWN,
                Capacity::unbounded(),
            )
            .await
            .unwrap();
        store
            .delete_instance(InstanceId::from_u128(1))
            .await
            .unwrap();
        let released_at = clock.now();
        clock.advance(TimeDuration::hours(25));
        store.claim_name("web", other.id, COOLDOWN).await.unwrap();
        let record = store.released_name("web").await.unwrap();
        assert_eq!(record.previous_owner_id, owner.id);
        assert_eq!(record.released_at, released_at);
    }

    #[tokio::test]
    async fn rename_releases_old_name() {
        let clock = test_clock();
        let store = new_test_store_with_clock(clock).await;
        let (owner, host) = seed_store(&store).await;
        let other = store
            .register_user("bob", "bob@example.org", None, test_range())
            .await
            .unwrap();
        store
            .create_instance(
                test_instance(1, "old-name", &owner, &host),
                COOLDOWN,
                Capacity::unbounded(),
            )
            .await
            .unwrap();
        store
            .rename_instance(InstanceId::from_u128(1), "new-name", COOLDOWN)
            .await
            .unwrap();
        assert_eq!(
            store.instance(InstanceId::from_u128(1)).await.unwrap().name,
            "new-name"
        );
        assert!(matches!(
            store.instance_by_name("old-name").await,
            Err(Error::NotFound)
        ));
        assert!(matches!(
            store.claim_name("old-name", other.id, COOLDOWN).await,
            Err(Error::NameCooldown { .. })
        ));
        store
            .claim_name("old-name", owner.id, COOLDOWN)
            .await
            .unwrap();

        let other_instance = test_instance(2, "bob-web", &other, &host);
        store
            .create_instance(other_instance.clone(), COOLDOWN, Capacity::unbounded())
            .await
            .unwrap();
        store.delete_instance(other_instance.uuid).await.unwrap();
        assert!(matches!(
            store
                .rename_instance(InstanceId::from_u128(1), "bob-web", COOLDOWN)
                .await,
            Err(Error::NameCooldown { .. })
        ));
    }

    #[tokio::test]
    async fn create_instance_respects_cooldown() {
        let clock = test_clock();
        let store = new_test_store_with_clock(clock.clone()).await;
        let (owner, host) = seed_store(&store).await;
        let other = store
            .register_user("bob", "bob@example.org", None, test_range())
            .await
            .unwrap();
        store
            .create_instance(
                test_instance(1, "web", &owner, &host),
                COOLDOWN,
                Capacity::unbounded(),
            )
            .await
            .unwrap();
        store
            .delete_instance(InstanceId::from_u128(1))
            .await
            .unwrap();
        clock.advance(TimeDuration::minutes(30));

        let instance = test_instance(2, "web", &other, &host);
        match store
            .create_instance(instance.clone(), COOLDOWN, Capacity::unbounded())
            .await
            .unwrap_err()
        {
            Error::NameCooldown { remaining, .. } => {
                assert_eq!(remaining, COOLDOWN - Duration::from_secs(30 * 60));
            }
            error => panic!("got {error}, want NameCooldown"),
        }
        assert!(matches!(
            store.instance(instance.uuid).await,
            Err(Error::NotFound)
        ));
        store
            .create_instance(
                test_instance(3, "web", &owner, &host),
                COOLDOWN,
                Capacity::unbounded(),
            )
            .await
            .unwrap();
    }
}
