//! What libvirt holds, read with the client the control plane uses
//! (SPEC 5), so a connection that fails here fails for `bentod` too.

use std::path::Path;
use std::time::Duration;

use bento_hypervisor::{Client, Hypervisor};
use bento_types::State;

use crate::error::ReadError;

/// Keeps a hung `virtqemud` from stopping the screen from drawing.
const CENSUS_TIMEOUT: Duration = Duration::from_secs(3);

/// Every domain of the connection by state, not only Bento's: a domain
/// another tool left behind still takes memory from the host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Census {
    pub running: usize,
    pub stopped: usize,
    pub starting: usize,
    pub names: Vec<(String, State)>,
}

impl Census {
    pub fn total(&self) -> usize {
        self.running + self.stopped + self.starting
    }
}

/// Connects, counts, and closes. No connection is held between frames.
pub async fn census(socket: Option<&Path>) -> Result<Census, ReadError> {
    let work = async {
        let client = Client::connect(socket).await?;
        let domains = client.list().await;
        let _ = client.close().await;
        Ok::<_, ReadError>(domains?)
    };
    let domains = tokio::time::timeout(CENSUS_TIMEOUT, work)
        .await
        .map_err(|_| ReadError::LibvirtTimeout(CENSUS_TIMEOUT))??;

    let mut census = Census::default();
    for domain in domains {
        match domain.state {
            State::Running => census.running += 1,
            State::Stopped => census.stopped += 1,
            State::Starting | State::Provisioning => census.starting += 1,
        }
        census.names.push((domain.name, domain.state));
    }
    census.names.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(census)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_missing_socket_reports_the_reason_rather_than_hanging() {
        let error = census(Some(Path::new("/no/such/libvirt-sock")))
            .await
            .expect_err("no socket");
        assert!(!error.to_string().is_empty());
    }
}
