//! The controller lease: acquire at startup, renew while serving, stop the
//! process the moment it cannot be proven held (SPEC 15.4).

use std::ops::ControlFlow;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use bento_store::Store;
use bento_types::Lease;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::every;

pub(super) const TTL: Duration = Duration::from_secs(30);

/// What one renewal attempt means for this process.
#[derive(Debug)]
pub(super) enum Renewal {
    /// Still ours, with the new expiry.
    Held(Lease),
    /// Another process took over; this one must not dispatch.
    Lost,
    /// The store could not say. The lease cannot be proven held, so this
    /// process stops before it dispatches stale work.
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
/// first renewal comes one period after the start. A lost or unprovable lease
/// cancels `cancellation`, which stops the whole control plane.
pub(super) fn spawn_renewal(
    store: Store,
    holder_id: String,
    sender: watch::Sender<Lease>,
    cancellation: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        every(TTL / 3, &cancellation, || async {
            let renewal =
                Renewal::from_store(store.renew_lease(holder_id.clone(), TTL).await);
            match renewal {
                Renewal::Held(lease) => {
                    sender.send_replace(lease);
                    ControlFlow::Continue(())
                }
                Renewal::Lost => {
                    tracing::error!(
                        "controller lease lost; this process has been replaced and must not dispatch"
                    );
                    cancellation.cancel();
                    ControlFlow::Break(())
                }
                Renewal::Unknown(error) => {
                    tracing::error!(
                        %error,
                        "controller lease renewal failed; this process must not dispatch"
                    );
                    cancellation.cancel();
                    ControlFlow::Break(())
                }
            }
        })
        .await;
    })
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
        task.await.unwrap();
        assert!(cancellation.is_cancelled());
    }
}
