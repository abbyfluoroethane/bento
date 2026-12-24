//! The controller lease: acquire at startup, renew while serving, stop the
//! process the moment it cannot be proven held.

use std::future::Future;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use bento_store::Store;
use bento_types::Lease;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(super) const TTL: Duration = Duration::from_secs(30);

/// The pause between attempts after a renewal the store could not answer.
const RETRY_EVERY: Duration = Duration::from_secs(1);

/// How long after the last success the renewal still tries again. One
/// attempt can block for the store's 5-second busy timeout, so this leaves
/// room for one before the lease runs out.
const GIVE_UP_AFTER: Duration = Duration::from_secs(20);

/// What one renewal attempt means for this process.
#[derive(Debug)]
pub(super) enum Renewal {
    /// Still ours, with the new expiry.
    Held(Lease),
    /// Another process took over; this one must not dispatch.
    Lost,
    /// The store could not say. The lease lasts until its expiry, so there
    /// is time to ask again.
    Unknown(bento_store::Error),
}

impl Renewal {
    pub(super) fn from_store(result: Result<Lease, bento_store::Error>) -> Self {
        match result {
            Ok(lease) => Renewal::Held(lease),
            Err(bento_store::Error::LeaseLost) => Renewal::Lost,
            Err(error) => Renewal::Unknown(error),
        }
    }
}

pub(super) async fn acquire(store: &Store, holder_id: String) -> Result<Lease> {
    match store.acquire_lease(holder_id, TTL).await {
        Ok(lease) => Ok(lease),
        Err(bento_store::Error::LeaseHeld { holder, expires_at }) => bail!(
            "control plane cannot start: controller lease is held by {holder} until {expires_at}"
        ),
        Err(error) => Err(error).context("acquire controller lease"),
    }
}

/// Renews every third of the TTL. The lease already has a full TTL, so the
/// first renewal comes one period after the start.
///
/// A store that cannot answer, such as one another process keeps locked, is
/// asked again until [`GIVE_UP_AFTER`] has passed since the last success:
/// until then the lease is still held. A lease that is lost, or that cannot
/// be proven held for that long, cancels `cancellation`, which stops the
/// whole control plane, and returns the reason, so the process exits with
/// an error and systemd starts it again.
pub(super) fn spawn_renewal(
    store: Store,
    holder_id: String,
    sender: watch::Sender<Lease>,
    cancellation: CancellationToken,
) -> tokio::task::JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let renew = || store.renew_lease(holder_id.clone(), TTL);
        let result = renew_until_cancelled(renew, &sender, &cancellation).await;
        if let Err(error) = &result {
            tracing::error!(
                error = %format!("{error:#}"),
                "controller lease not held; this process must not dispatch"
            );
        }
        cancellation.cancel();
        result
    })
}

async fn renew_until_cancelled<F, Fut>(
    mut renew: F,
    sender: &watch::Sender<Lease>,
    cancellation: &CancellationToken,
) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Lease, bento_store::Error>>,
{
    // The monotonic clock: a wall clock step must not shorten the wait.
    let mut renewed = Instant::now();
    let mut wait = TTL / 3;
    loop {
        tokio::select! {
            () = cancellation.cancelled() => return Ok(()),
            () = tokio::time::sleep(wait) => {}
        }
        let started = Instant::now();
        match Renewal::from_store(renew().await) {
            Renewal::Held(lease) => {
                sender.send_replace(lease);
                renewed = started;
                wait = TTL / 3;
            }
            Renewal::Lost => bail!("another controller took the lease"),
            Renewal::Unknown(error) if renewed.elapsed() < GIVE_UP_AFTER => {
                tracing::warn!(%error, "controller lease renewal failed; trying again");
                wait = RETRY_EVERY;
            }
            Renewal::Unknown(error) => {
                return Err(error).context("renew the controller lease");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease() -> Lease {
        Lease {
            holder_id: "a".into(),
            epoch: 1,
            expires_at: time::OffsetDateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn a_renewal_is_held_lost_or_unknown() {
        assert!(matches!(Renewal::from_store(Ok(lease())), Renewal::Held(_)));
        assert!(matches!(
            Renewal::from_store(Err(bento_store::Error::LeaseLost)),
            Renewal::Lost
        ));
        assert!(matches!(
            Renewal::from_store(Err(bento_store::Error::NotFound)),
            Renewal::Unknown(_)
        ));
    }

    #[tokio::test]
    async fn startup_refuses_a_lease_held_by_another_process() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("bento.db"))
            .await
            .unwrap();
        let held = store.acquire_lease("controller-a", TTL).await.unwrap();

        let error = acquire(&store, "controller-b".into())
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("control plane cannot start"), "{error}");
        assert!(error.contains("controller-a"), "{error}");
        assert!(error.contains(&held.expires_at.to_string()), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_lease_stops_the_control_plane() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("bento.db"))
            .await
            .unwrap();
        let mine = store.acquire_lease("controller-a", TTL).await.unwrap();
        let (sender, _receiver) = watch::channel(mine);
        let cancellation = CancellationToken::new();
        // Another process takes over after ours is released.
        store.release_lease("controller-a").await.unwrap();
        store.acquire_lease("controller-b", TTL).await.unwrap();

        let task = spawn_renewal(store, "controller-a".into(), sender, cancellation.clone());
        tokio::time::advance(TTL).await;
        // The error is what makes the process exit non-zero.
        assert!(task.await.unwrap().is_err());
        assert!(cancellation.is_cancelled());
    }

    #[tokio::test]
    async fn a_cancelled_renewal_is_not_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("bento.db"))
            .await
            .unwrap();
        let mine = store.acquire_lease("controller-a", TTL).await.unwrap();
        let (sender, _receiver) = watch::channel(mine);
        let cancellation = CancellationToken::new();
        let task = spawn_renewal(store, "controller-a".into(), sender, cancellation.clone());
        cancellation.cancel();
        assert!(task.await.unwrap().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_store_that_answers_again_in_time_keeps_the_control_plane_up() {
        let (sender, _receiver) = watch::channel(lease());
        let cancellation = CancellationToken::new();
        let mut attempts = 0;
        let renew = || {
            attempts += 1;
            // Two failures, then a store that answers.
            let answer = match attempts {
                1 | 2 => Err(bento_store::Error::NotFound),
                _ => Ok(lease()),
            };
            if attempts == 6 {
                cancellation.cancel();
            }
            std::future::ready(answer)
        };

        renew_until_cancelled(renew, &sender, &cancellation)
            .await
            .unwrap();

        assert_eq!(attempts, 6);
    }

    #[tokio::test(start_paused = true)]
    async fn a_store_that_never_answers_ends_with_an_error_before_the_lease_does() {
        let (sender, _receiver) = watch::channel(lease());
        let cancellation = CancellationToken::new();
        let started = Instant::now();
        let renew = || std::future::ready(Err(bento_store::Error::NotFound));

        let error = renew_until_cancelled(renew, &sender, &cancellation)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("renew the controller lease"));
        assert!(started.elapsed() >= GIVE_UP_AFTER);
        assert!(started.elapsed() < TTL);
    }
}
