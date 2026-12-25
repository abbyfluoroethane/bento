//! `bentod runner`: the agent of a machine that is not the controller, over
//! HTTP.
//!
//! The network between the machines is the trust boundary. What a runner
//! checks is that the controller means *this* machine and is the newest
//! controller: it remembers the highest epoch it accepted and refuses a lower
//! one, so a controller that was replaced cannot act on a VM any more.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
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

/// Both sides must agree on it. Raise it when [`Op`] changes shape.
pub const PROTOCOL: u32 = 5;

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
    let response =
        http.post(url).json(envelope).timeout(timeout).send().await.map_err(|error| {
            tracing::debug!(endpoint, "calling a runner: {error:#}");
            refuse(
                503,
                if error.is_timeout() {
                    "it did not answer in time"
                } else {
                    "it cannot be reached"
                },
            )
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
        let mut accepted = self.epoch.lock().unwrap_or_else(PoisonError::into_inner);
        if epoch < *accepted {
            bail!("a newer controller has taken over (epoch {accepted}, this one has {epoch})");
        }
        if epoch > *accepted {
            std::fs::write(&self.epoch_file, epoch.to_string())
                .with_context(|| format!("write {}", self.epoch_file.display()))?;
            *accepted = epoch;
        }
        Ok(())
    }
}

pub async fn serve(config: &Config) -> Result<()> {
    let epoch_file = config.runner.fence_db.with_extension("epoch");
    let epoch = match std::fs::read_to_string(&epoch_file) {
        Ok(text) => text.trim().parse().with_context(|| epoch_file.display().to_string())?,
        Err(_) => 0,
    };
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
        )
        .await;
    match done.map_err(anyhow::Error::from).flatten() {
        Ok(value) => answer(StatusCode::OK, value),
        Err(error) => {
            let refusal = error.downcast_ref::<Refusal>().map(|refusal| refusal.status);
            let status = refusal.and_then(|status| StatusCode::from_u16(status).ok());
            answer(
                status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                json!({ "error": format!("{error:#}") }),
            )
        }
    }
}

fn answer(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}
