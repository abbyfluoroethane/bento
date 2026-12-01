//! OIDC provider discovery, retried in the background.
//!
//! The provider is typically a rootless user unit that a root system unit
//! cannot order itself after, so one attempt at startup loses a race after
//! every reboot. The provider is wired once, so a lost race would leave login
//! answering 500 for the life of the process. Retrying costs an idle task.

use std::sync::Arc;
use std::time::Duration;

const INITIAL: Duration = Duration::from_secs(2);
const MAX: Duration = Duration::from_secs(60);

/// Doubling wait between attempts, capped at [`MAX`].
#[derive(Debug)]
struct Backoff(Duration);

impl Backoff {
    fn new() -> Self {
        Backoff(INITIAL)
    }

    /// The wait before the next attempt; the one after is twice as long.
    fn next(&mut self) -> Duration {
        let wait = self.0;
        self.0 = (self.0 * 2).min(MAX);
        wait
    }
}

pub(super) struct Provider {
    pub(super) issuer: String,
    pub(super) client_id: String,
    pub(super) client_secret: String,
    pub(super) redirect: String,
}

/// Retries until the provider answers, then installs it in `auth`.
pub(super) fn spawn_discovery(auth: Arc<bento_auth::Service>, provider: Provider) {
    tokio::spawn(async move {
        let mut backoff = Backoff::new();
        for attempt in 1_u32.. {
            match bento_auth::ProviderClient::discover(
                &provider.issuer,
                &provider.client_id,
                &provider.client_secret,
                &provider.redirect,
            )
            .await
            {
                Ok(client) => {
                    let client = Arc::new(client);
                    auth.install_oidc(client.clone(), client);
                    tracing::info!(issuer = %provider.issuer, attempt, "OIDC discovered; dashboard login is up");
                    return;
                }
                Err(error) => {
                    let retry_in = backoff.next();
                    // Warn on every attempt: login is down the whole time, and
                    // the cap makes it at most a line a minute.
                    tracing::warn!(
                        issuer = %provider.issuer,
                        %error,
                        attempt,
                        ?retry_in,
                        "OIDC discovery failed; dashboard login is disabled until it succeeds"
                    );
                    tokio::time::sleep(retry_in).await;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_doubles_to_a_cap() {
        let mut backoff = Backoff::new();
        let waits: Vec<u64> = (0..8).map(|_| backoff.next().as_secs()).collect();
        assert_eq!(waits, [2, 4, 8, 16, 32, 60, 60, 60]);
    }
}
