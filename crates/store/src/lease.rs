//! The controller lease and dispatch generations.
//!
//! The lease is the fence. A runner records the highest controller epoch it
//! accepted and refuses every lower one, so a second controller cannot
//! drive a runner behind the first one's back. Each acquisition raises the
//! epoch, which is why acquiring is a write.

use std::time::Duration;

use bento_types::Lease;
use rusqlite::{OptionalExtension, Transaction, params};
use time::OffsetDateTime;

use crate::{Error, Result, Store, format_time, parse_time};

/// How many generations one epoch reserves. A controller restored from an
/// older database still dispatches above what a runner accepted from the
/// controller before it.
const GENERATIONS_PER_EPOCH: i64 = 1_000_000;

/// The lease row. `holder_id` NULL in the table is `Free`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LeaseState {
    Free {
        epoch: i64,
    },
    Held {
        holder: String,
        epoch: i64,
        expires_at: OffsetDateTime,
    },
}

impl LeaseState {
    /// The state after `who` acquires. A live lease of another holder
    /// refuses; anything else is taken at the next epoch.
    fn acquire(&self, who: &str, now: OffsetDateTime, ttl: Duration) -> Result<Self> {
        if let Self::Held {
            holder, expires_at, ..
        } = self
            && holder != who
            && *expires_at > now
        {
            return Err(Error::LeaseHeld {
                holder: holder.clone(),
                expires_at: *expires_at,
            });
        }
        Ok(Self::Held {
            holder: who.to_string(),
            epoch: self.epoch() + 1,
            expires_at: now + ttl,
        })
    }

    /// The state after `who` renews. Only the holder may, also after the
    /// expiry: a lease nobody else took is still this controller's, and a
    /// clock step must not take it away. A later controller
    /// replaces the holder, and that is what loses the lease. The epoch
    /// stays, because a renewal is the same controller still alive.
    fn renew(&self, who: &str, now: OffsetDateTime, ttl: Duration) -> Result<Self> {
        match self {
            Self::Held { holder, epoch, .. } if holder == who => Ok(Self::Held {
                holder: holder.clone(),
                epoch: *epoch,
                expires_at: now + ttl,
            }),
            _ => Err(Error::LeaseLost),
        }
    }

    /// The state after `who` releases. Anyone else's release changes
    /// nothing. The epoch stays; the next acquisition raises it.
    fn release(self, who: &str) -> Self {
        match self {
            Self::Held { holder, epoch, .. } if holder == who => Self::Free { epoch },
            other => other,
        }
    }

    fn epoch(&self) -> i64 {
        match self {
            Self::Free { epoch } | Self::Held { epoch, .. } => *epoch,
        }
    }

    /// The lease value, when someone holds it.
    fn held(&self) -> Option<Lease> {
        match self {
            Self::Free { .. } => None,
            Self::Held {
                holder,
                epoch,
                expires_at,
            } => Some(Lease {
                holder_id: holder.clone(),
                epoch: *epoch,
                expires_at: *expires_at,
            }),
        }
    }

    fn read(tx: &rusqlite::Connection) -> Result<Self> {
        let (holder, epoch, expires): (Option<String>, i64, Option<String>) = tx.query_row(
            "SELECT holder_id, epoch, expires_at FROM controller_lease WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        Ok(match (holder, expires) {
            (Some(holder), Some(expires)) => Self::Held {
                holder,
                epoch,
                expires_at: parse_time(2, &expires)?,
            },
            _ => Self::Free { epoch },
        })
    }

    fn write(&self, tx: &Transaction<'_>) -> Result<()> {
        let (holder, expires) = match self {
            Self::Free { .. } => (None, None),
            Self::Held {
                holder, expires_at, ..
            } => (Some(holder.as_str()), Some(format_time(*expires_at)?)),
        };
        tx.execute(
            "UPDATE controller_lease SET holder_id = ?, epoch = ?, expires_at = ? WHERE id = 1",
            params![holder, self.epoch(), expires],
        )?;
        Ok(())
    }
}

impl Store {
    /// Takes the controller lease, or reports who holds it. The write
    /// transaction keeps the check and the claim from interleaving with
    /// another process.
    pub async fn acquire_lease(
        &self,
        holder_id: impl Into<String>,
        ttl: Duration,
    ) -> Result<Lease> {
        let holder_id = holder_id.into();
        let clock = self.clock.clone();
        self.with_tx(move |tx| {
            let next = LeaseState::read(tx)?.acquire(&holder_id, clock.now(), ttl)?;
            next.write(tx)?;
            Ok(next.held().expect("an acquired lease is held"))
        })
        .await
    }

    /// Extends a lease this process still holds.
    pub async fn renew_lease(&self, holder_id: impl Into<String>, ttl: Duration) -> Result<Lease> {
        let holder_id = holder_id.into();
        let clock = self.clock.clone();
        self.with_tx(move |tx| {
            let next = LeaseState::read(tx)?.renew(&holder_id, clock.now(), ttl)?;
            next.write(tx)?;
            Ok(next.held().expect("a renewed lease is held"))
        })
        .await
    }

    /// Gives up the lease, so the next controller need not wait it out.
    pub async fn release_lease(&self, holder_id: impl Into<String>) -> Result<()> {
        let holder_id = holder_id.into();
        self.with_tx(move |tx| LeaseState::read(tx)?.release(&holder_id).write(tx))
            .await
    }

    /// Reads the lease without taking it, or `None` when it is free.
    ///
    /// A process that is not the controller names the current controller
    /// and epoch when it sends a runner a change. An expired
    /// lease still reads as held until someone acquires over it.
    pub async fn lease(&self) -> Result<Option<Lease>> {
        self.with_conn(|conn| Ok(LeaseState::read(conn)?.held()))
            .await
    }

    /// The next generation to dispatch for one object.
    ///
    /// It increases across every process that dispatches: `serve` and the
    /// SSH frontend both change instances, so two in-memory counters would
    /// collide. The epoch floors it.
    pub async fn next_dispatch_generation(
        &self,
        object_id: impl Into<String>,
        epoch: i64,
    ) -> Result<i64> {
        let object_id = object_id.into();
        self.with_tx(move |tx| {
            let previous: Option<i64> = tx
                .query_row(
                    "SELECT generation FROM dispatch_generations WHERE object_id = ?",
                    [&object_id],
                    |row| row.get(0),
                )
                .optional()?;
            let next = generation_after(previous, epoch);
            tx.execute(
                "INSERT INTO dispatch_generations (object_id, generation) VALUES (?1, ?2) \
                 ON CONFLICT(object_id) DO UPDATE SET generation = ?2",
                params![object_id, next],
            )?;
            Ok(next)
        })
        .await
    }
}

fn generation_after(previous: Option<i64>, epoch: i64) -> i64 {
    let floor = epoch.saturating_mul(GENERATIONS_PER_EPOCH) + 1;
    previous.map_or(floor, |previous| (previous + 1).max(floor))
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::tests::{new_test_store, new_test_store_with_clock, test_clock};

    const NOW: OffsetDateTime = datetime!(2026-01-01 0:00 UTC);
    const TTL: Duration = Duration::from_secs(10);

    fn held(holder: &str, epoch: i64, expires_at: OffsetDateTime) -> LeaseState {
        LeaseState::Held {
            holder: holder.into(),
            epoch,
            expires_at,
        }
    }

    #[test]
    fn a_free_lease_is_taken_at_the_next_epoch() {
        let next = LeaseState::Free { epoch: 4 }
            .acquire("a", NOW, TTL)
            .unwrap();
        assert_eq!(next, held("a", 5, NOW + TTL));
    }

    #[test]
    fn a_live_lease_of_another_holder_refuses_an_acquisition() {
        let state = held("a", 1, NOW + TTL);
        assert!(matches!(
            state.acquire("b", NOW, TTL),
            Err(Error::LeaseHeld { holder, .. }) if holder == "a"
        ));
    }

    #[test]
    fn an_expired_lease_and_the_holders_own_lease_are_taken_at_the_next_epoch() {
        let expired = held("a", 1, NOW);
        assert_eq!(
            expired.acquire("b", NOW, TTL).unwrap(),
            held("b", 2, NOW + TTL)
        );
        let own = held("a", 1, NOW + TTL);
        assert_eq!(own.acquire("a", NOW, TTL).unwrap(), held("a", 2, NOW + TTL));
    }

    #[test]
    fn renewal_keeps_the_epoch_and_needs_the_same_holder() {
        let state = held("a", 3, NOW + TTL);
        assert_eq!(
            state.renew("a", NOW + TTL / 2, TTL).unwrap(),
            held("a", 3, NOW + TTL / 2 + TTL)
        );
        assert!(matches!(state.renew("b", NOW, TTL), Err(Error::LeaseLost)));
        // Expired, and still nobody else's.
        assert_eq!(
            state.renew("a", NOW + TTL * 2, TTL).unwrap(),
            held("a", 3, NOW + TTL * 3)
        );
        assert!(matches!(
            LeaseState::Free { epoch: 3 }.renew("a", NOW, TTL),
            Err(Error::LeaseLost)
        ));
    }

    #[test]
    fn only_the_holder_releases_and_the_epoch_stays() {
        let state = held("a", 3, NOW + TTL);
        assert_eq!(state.clone().release("b"), state);
        assert_eq!(state.release("a"), LeaseState::Free { epoch: 3 });
    }

    #[test]
    fn a_generation_never_falls_and_the_epoch_floors_it() {
        assert_eq!(generation_after(None, 0), 1);
        assert_eq!(generation_after(Some(1), 0), 2);
        assert_eq!(generation_after(Some(2), 3), 3_000_001);
        assert_eq!(generation_after(Some(3_000_005), 3), 3_000_006);
    }

    #[tokio::test]
    async fn only_one_controller_holds_the_lease_and_every_acquisition_raises_the_epoch() {
        let clock = test_clock();
        let store = new_test_store_with_clock(clock.clone()).await;
        assert!(store.lease().await.unwrap().is_none());

        let first = store.acquire_lease("a", TTL).await.unwrap();
        assert_eq!(first.epoch, 1);
        assert!(matches!(
            store.acquire_lease("b", TTL).await,
            Err(Error::LeaseHeld { .. })
        ));
        assert_eq!(store.renew_lease("a", TTL).await.unwrap().epoch, 1);

        store.release_lease("a").await.unwrap();
        assert!(store.lease().await.unwrap().is_none());
        assert_eq!(store.acquire_lease("b", TTL).await.unwrap().epoch, 2);
        assert!(matches!(
            store.renew_lease("a", TTL).await,
            Err(Error::LeaseLost)
        ));
    }

    #[tokio::test]
    async fn an_expired_lease_is_taken_by_the_next_controller() {
        let clock = test_clock();
        let store = new_test_store_with_clock(clock.clone()).await;
        store.acquire_lease("a", TTL).await.unwrap();
        clock.advance(time::Duration::seconds(11));
        assert_eq!(store.acquire_lease("b", TTL).await.unwrap().epoch, 2);
        assert!(matches!(
            store.renew_lease("a", TTL).await,
            Err(Error::LeaseLost)
        ));
    }

    #[tokio::test]
    async fn a_clock_step_does_not_take_the_lease_from_its_only_holder() {
        let clock = test_clock();
        let store = new_test_store_with_clock(clock.clone()).await;
        store.acquire_lease("a", TTL).await.unwrap();
        clock.advance(time::Duration::hours(1));
        assert_eq!(store.renew_lease("a", TTL).await.unwrap().epoch, 1);
    }

    #[tokio::test]
    async fn a_dispatch_generation_never_repeats_across_processes() {
        // `serve` and the SSH frontend both change instances. Two
        // in-memory counters would both start at one and give the same
        // generation to two different orders, which a runner refuses as a
        // conflict because it cannot tell which is right.
        let store = new_test_store().await;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..5 {
            for _ in 0..2 {
                let generation = store.next_dispatch_generation("web", 3).await.unwrap();
                assert!(
                    seen.insert(generation),
                    "generation {generation} was handed out twice"
                );
            }
        }
        // Strictly increasing, and floored by the epoch.
        let mut sorted: Vec<_> = seen.into_iter().collect();
        sorted.sort_unstable();
        assert!(sorted[0] > 3 * 1_000_000);
        assert!(sorted.windows(2).all(|pair| pair[1] > pair[0]));

        // A different object keeps its own count.
        let other = store.next_dispatch_generation("db", 3).await.unwrap();
        assert_eq!(other, 3 * 1_000_000 + 1);
    }

    #[tokio::test]
    async fn a_later_epoch_lifts_the_generation_above_the_old_one() {
        // A controller that took the lease after another must dispatch
        // above whatever the runner already accepted from its
        // predecessor, even for an object it has never touched.
        let store = new_test_store().await;
        let first = store.next_dispatch_generation("web", 1).await.unwrap();
        let second = store.next_dispatch_generation("web", 9).await.unwrap();
        assert!(second > first, "{second} did not rise above {first}");
        assert!(second > 9 * 1_000_000);
    }
}
