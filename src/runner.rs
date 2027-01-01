//! `bentod runner`: the agent of a machine that is not the controller, over
//! HTTP.
//!
//! The network between the machines is the trust boundary. What a runner
//! checks is that the controller means *this* machine and is the newest
//! controller: it remembers the highest epoch it accepted and refuses a lower
//! one, so a controller that was replaced cannot act on a VM any more.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::Config;
use crate::error::{Context, Refusal, Result, bail, refuse};
use crate::node::{Agent, Op, machine_id};
use crate::types::lock_unpoison;

/// Both sides must agree on it. Raise it when [`Op`] changes shape.
pub const PROTOCOL: u32 = 6;

#[derive(Debug, Serialize, Deserialize)]
pub struct Envelope {
    pub protocol: u32,
    /// The machine this is for. `None` before the first answer.
    pub machine_id: Option<String>,
    pub epoch: i64,
    pub op: Op,
}

/// Sends one operation to a runner.
pub async fn call(
    http: &reqwest::Client,
    endpoint: &str,
    envelope: &Envelope,
    timeout: Duration,
) -> Result<Value> {
    let url = format!("{}/rpc", endpoint.trim_end_matches('/'));
    let sent = http.post(url).json(envelope).timeout(timeout).send().await;
    let response = sent.map_err(|error| {
        tracing::debug!(endpoint, "calling a runner: {error:#}");
        let late = error.is_timeout();
        refuse(503, if late { "it did not answer in time" } else { "it cannot be reached" })
    })?;
    let status = response.status();
    let body: Value = response.json().await.with_context(|| {
        format!("the runner answered {status}; does it run the same version of bentod?")
    })?;
    if status.is_success() {
        return Ok(body);
    }
    let message = body["error"].as_str().unwrap_or("the runner failed").to_owned();
    // A refusal keeps its status, so the user sees the same one for a VM on
    // any machine.
    if status.is_client_error() {
        Err(refuse(status.as_u16(), message))
    } else {
        bail!("{message}")
    }
}

struct Runner {
    agent: Agent,
    machine_id: String,
    epoch: Mutex<i64>,
    epoch_file: PathBuf,
}

impl Runner {
    fn admit(&self, envelope: &Envelope) -> Result<()> {
        if envelope.protocol != PROTOCOL {
            let theirs = envelope.protocol;
            bail!(
                "this runner speaks protocol {PROTOCOL}, the controller {theirs}: install one version"
            );
        }
        if envelope.machine_id.as_ref().is_some_and(|id| *id != self.machine_id) {
            bail!("this is machine {}, not the one the controller expects", self.machine_id);
        }
        self.obey(envelope.epoch)
    }

    /// Refuses a controller that was replaced, and remembers a newer one.
    fn obey(&self, epoch: i64) -> Result<()> {
        let mut accepted = lock_unpoison(&self.epoch);
        if epoch < *accepted {
            bail!("a newer controller has taken over (epoch {accepted}, this one has {epoch})");
        }
        if epoch > *accepted {
            write_epoch(&self.epoch_file, epoch)?;
            *accepted = epoch;
        }
        Ok(())
    }
}

fn read_epoch(path: &Path) -> Result<i64> {
    match std::fs::read_to_string(path) {
        Ok(text) => text.trim().parse().with_context(|| format!("parse {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn write_epoch(path: &Path, epoch: i64) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("epoch.tmp.{}", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(epoch.to_string().as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    if let Err(error) = write() {
        let _ = std::fs::remove_file(&tmp);
        return Err(error).with_context(|| format!("write {}", path.display()));
    }
    Ok(())
}

pub async fn serve(config: &Config) -> Result<()> {
    let epoch_file = config.runner.fence_db.with_extension("epoch");
    let epoch = read_epoch(&epoch_file)?;
    let runner = Arc::new(Runner {
        agent: Agent::new(config)?,
        machine_id: machine_id()?,
        epoch: Mutex::new(epoch),
        epoch_file,
    });
    let machine = runner.machine_id.clone();
    let router = Router::new()
        .route("/rpc", post(rpc))
        // A network description grows with users and published VMs.
        .layer(axum::extract::DefaultBodyLimit::max(16 << 20))
        .with_state(runner);
    let listener = tokio::net::TcpListener::bind(config.runner.listen)
        .await
        .with_context(|| format!("listen on {}", config.runner.listen))?;
    tracing::info!(listen = %config.runner.listen, machine, epoch, "runner listening");
    axum::serve(listener, router).with_graceful_shutdown(crate::shutdown()).await?;
    Ok(())
}

async fn rpc(State(runner): State<Arc<Runner>>, Json(envelope): Json<Envelope>) -> Response {
    if let Err(error) = runner.admit(&envelope) {
        tracing::warn!("refused a controller: {error:#}");
        return answer(StatusCode::SERVICE_UNAVAILABLE, json!({ "error": format!("{error:#}") }));
    }
    // The operation finishes even when the controller stops waiting.
    let done =
        tokio::spawn(
            async move { runner.agent.run(envelope.op, || runner.obey(envelope.epoch)).await },
        );
    match done.await.map_err(anyhow::Error::from).flatten() {
        Ok(value) => answer(StatusCode::OK, value),
        Err(error) => {
            let refusal = error.downcast_ref::<Refusal>();
            let status = refusal.and_then(|refusal| StatusCode::from_u16(refusal.status).ok());
            let status = status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            answer(status, json!({ "error": format!("{error:#}") }))
        }
    }
}

fn answer(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_round_trips_atomically_and_does_not_fail_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.epoch");
        assert_eq!(read_epoch(&path).unwrap(), 0);

        write_epoch(&path, 42).unwrap();
        assert_eq!(read_epoch(&path).unwrap(), 42);
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1);

        std::fs::write(&path, "corrupt").unwrap();
        assert!(read_epoch(&path).is_err());

        // Non-NotFound I/O error (path is a directory) must not fall back to 0.
        let subdir = dir.path().join("is-a-dir");
        std::fs::create_dir(&subdir).unwrap();
        assert!(read_epoch(&subdir).is_err());
    }
}
