//! The control plane's HTTP surface: the JSON API and the web terminal
//! socket (SPEC 17, 18.3).
//!
//! The dashboard is a single-page app in `bento-dashboard` that reads only
//! this API, so the API carries every operation the dashboard offers:
//! instance CRUD, lifecycle actions, rename, copy, resize, port, visibility,
//! shares, images, machines, metrics, SSH keys, whoami, the operator pages,
//! and the database download of SPEC 16.3.

mod fleet;
mod instances;
mod interfaces;
mod misc;
mod origin;
mod placeholder;
mod terminal;

pub(crate) use fleet::*;
pub(crate) use instances::*;
pub use interfaces::*;
pub(crate) use misc::*;
pub use origin::guard_origin;
pub use placeholder::PlaceholderMetrics;

#[cfg(test)]
mod dev;
#[cfg(test)]
pub(crate) mod tests;

use std::sync::Arc;

#[cfg(test)]
use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{HeaderValue, Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
#[cfg(test)]
use bento_store::Usage;
use bento_types::InstanceId;
#[cfg(test)]
use bento_types::{Instance, Share, SshKey, User, Visibility};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// Dependencies and operator policy for the API router.
pub struct Config {
    pub store: Arc<dyn Store>,
    pub lifecycle: Arc<dyn Lifecycle>,
    pub auth: Arc<dyn Authenticator>,

    /// Names that may download the database (SPEC 19.6).
    pub operators: std::collections::HashSet<String>,

    /// The documented database path shown to operators (SPEC 16.3).
    pub db_path: String,

    /// Resource measurements behind the dashboard charts.
    pub metrics: Arc<dyn Metrics>,
    /// Joins the web terminal to a guest shell (SPEC 17.6).
    pub console: Arc<dyn Console>,
    /// The control plane's domain, for the SSH hints the pages show.
    pub base_domain: String,
    /// The domain an instance publishes under, for the `name.<domain>` URLs
    /// the pages show (SPEC 10.1).
    pub instance_domain: String,
    /// Names an instance may not take (SPEC 10.4).
    pub reserved_names: Vec<String>,
    /// The operator defaults a new instance starts from (SPEC 18.1 `new`).
    pub defaults: CreateDefaults,
    /// Every configuration key as `serve` read it, secrets redacted, for the
    /// operator's configuration page (SPEC 19.6).
    pub settings: Vec<Setting>,
}

/// One configuration key and its value as text. The binary builds the list
/// and redacts every secret before it reaches this crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setting {
    /// The TOML table, such as `oidc`, or empty for a top-level key.
    pub section: String,
    pub key: String,
    pub value: String,
}

#[derive(Clone)]
pub(crate) struct AppState(pub(crate) Arc<Config>);

/// Builds the `/api/` router and the web terminal socket. It carries every
/// route under its full path and can therefore be merged directly with
/// `bento_dashboard::router()`, which answers every other dashboard path.
pub fn router(config: Arc<Config>) -> Router {
    let state = AppState(config);
    let routes = Router::new()
        .route("/api/whoami", get(handle_whoami))
        .route("/api/instances", get(list_instances).post(create_instance))
        .route(
            "/api/instances/{uuid}",
            get(get_instance).delete(delete_instance),
        )
        .route("/api/instances/{uuid}/metrics", get(instance_metrics))
        .route("/api/instances/{uuid}/start", post(start_instance))
        .route("/api/instances/{uuid}/stop", post(stop_instance))
        .route("/api/instances/{uuid}/restart", post(restart_instance))
        .route("/api/instances/{uuid}/rename", post(rename_instance))
        .route("/api/instances/{uuid}/copy", post(copy_instance))
        .route("/api/instances/{uuid}/resize", post(resize_instance))
        .route("/api/instances/{uuid}/port", post(set_port))
        .route("/api/instances/{uuid}/visibility", post(set_visibility))
        .route(
            "/api/instances/{uuid}/shares",
            get(list_shares).post(add_share),
        )
        .route("/api/instances/{uuid}/shares/{user}", delete(remove_share))
        .route("/api/instances/{uuid}/everyone", put(set_everyone_share))
        .route("/api/user-names", get(list_user_names))
        .route("/api/images", get(list_images))
        .route("/api/create-options", get(create_options))
        .route("/api/machines", get(list_machines))
        .route("/api/users", get(list_users))
        .route("/api/config", get(show_config))
        .route("/api/ssh-keys", get(list_ssh_keys).post(add_ssh_key))
        .route("/api/ssh-keys/{id}", delete(delete_ssh_key))
        .route("/api/db.sqlite", get(dump_db))
        // The terminal sits under the page path it serves, not under /api
        // (SPEC 17.6). It needs the session like every route here.
        .route("/vm/{uuid}/terminal/ws", get(terminal::socket))
        .route("/api/", any(not_found))
        .route("/api/{*path}", any(not_found))
        .layer(middleware::from_fn_with_state(state.clone(), authenticate));
    routes.with_state(state)
}

async fn authenticate(
    State(state): State<AppState>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    match state.0.auth.user_from_headers(request.headers()).await {
        Ok(user) => {
            request.extensions_mut().insert(user);
            next.run(request).await
        }
        Err(_) => error_response(StatusCode::UNAUTHORIZED, "unauthorized"),
    }
}

/// Parses an instance UUID from a request path. A malformed one names no
/// instance, so it answers like an unknown one.
pub(crate) fn instance_id(text: &str) -> Result<InstanceId, HandlerError> {
    text.parse()
        .map_err(|_| HandlerError::Failure(StoreError::NotFound.into()))
}

async fn not_found() -> Response {
    error_response(StatusCode::NOT_FOUND, "not found")
}

#[derive(Debug, Serialize, Deserialize)]
struct ErrorBody {
    error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cooldown_seconds: Option<u64>,
}

pub(crate) fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response {
    let mut body = serde_json::to_vec(value).expect("API response values serialize");
    body.push(b'\n');
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

/// The HTTP status and message an error maps to, shared by the JSON
/// contract and the HTML pages. The cooldown detail is folded into the
/// message here; the JSON mapping keeps it separately.
pub(crate) fn error_parts(error: &BackendError) -> (StatusCode, String) {
    match error {
        BackendError::Store(store_error) => match store_error {
            StoreError::NotFound => (StatusCode::NOT_FOUND, "not found".to_string()),
            StoreError::NameTaken => (StatusCode::CONFLICT, "that name is taken".to_string()),
            StoreError::SshKeyTaken => (
                StatusCode::CONFLICT,
                "that SSH key is already registered".to_string(),
            ),
            StoreError::Capacity { .. } | StoreError::NoPlacement { .. } => {
                (StatusCode::CONFLICT, store_error.to_string())
            }
            StoreError::NameCooldown { name, remaining } => (
                StatusCode::CONFLICT,
                format!(
                    "the name {name} was released by another user and is in cooldown for about {} more",
                    cooldown_text(remaining.as_secs())
                ),
            ),
        },
        BackendError::Status(status_error) => {
            (status_error.http_status(), status_error.to_string())
        }
        BackendError::Other(source) => {
            // A 500 is a server fault. Log it here, the one place every
            // handler passes through, so the journal holds the cause the
            // client saw. Display names one layer; the client and the
            // journal get the chain.
            let message = bento_types::error_chain(source.as_ref());
            tracing::error!(error = %message, "request failed with 500");
            (StatusCode::INTERNAL_SERVER_ERROR, message)
        }
    }
}

/// "3 h", "12 min", "40 s": a cooldown, rounded up.
pub(crate) fn cooldown_text(seconds: u64) -> String {
    if seconds >= 3600 {
        format!("{} h", seconds.div_ceil(3600))
    } else if seconds >= 60 {
        format!("{} min", seconds.div_ceil(60))
    } else {
        format!("{seconds} s")
    }
}

pub(crate) fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    json_response(
        status,
        &ErrorBody {
            error: message.into(),
            cooldown_seconds: None,
        },
    )
}

/// Maps persistence and lifecycle failures to the established HTTP contract.
pub(crate) fn mapped_error(error: BackendError) -> Response {
    if let BackendError::Store(store_error @ StoreError::NameCooldown { remaining, .. }) = &error {
        return json_response(
            StatusCode::CONFLICT,
            &ErrorBody {
                error: store_error.to_string(),
                cooldown_seconds: Some(remaining.as_secs()),
            },
        );
    }
    // JSON and HTML share one status decision, so a placement refusal is
    // HTTP 409 on both paths (SPEC 8.2).
    let (status, message) = error_parts(&error);
    error_response(status, message)
}

pub(crate) use bento_types::{BAD_NAME, valid_name};

/// The refusal for a name the operator reserved (SPEC 10.4). A reserved name
/// has a valid shape, so it needs its own message; `valid_name` cannot
/// carry the reason.
pub(crate) fn reserved_response(name: &str) -> axum::response::Response {
    error_response(
        StatusCode::BAD_REQUEST,
        bento_types::reserved_name_message(name),
    )
}

pub(crate) fn rfc3339(value: OffsetDateTime) -> String {
    if value == OffsetDateTime::UNIX_EPOCH {
        return String::new();
    }
    value
        .to_offset(time::UtcOffset::UTC)
        .format(time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second]Z"
        ))
        .unwrap_or_default()
}

pub(crate) fn optional_rfc3339(value: Option<OffsetDateTime>) -> String {
    value.map(rfc3339).unwrap_or_default()
}

pub(crate) async fn decode_json<T: for<'de> Deserialize<'de>>(
    request: Request<Body>,
) -> Result<T, HandlerError> {
    // A cross-site `text/plain` form post must not parse as JSON. A
    // browser form cannot send `application/json` without a preflight.
    let json = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .is_some_and(|mime| {
            mime.eq_ignore_ascii_case("application/json")
                || mime.to_ascii_lowercase().ends_with("+json")
        });
    if !json {
        return Err(StatusError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "the request body must be application/json",
        )
        .into());
    }
    let bytes = to_bytes(request.into_body(), 1 << 20)
        .await
        .map_err(bad_body)?;
    serde_json::from_slice(&bytes).map_err(bad_body)
}

fn bad_body(error: impl std::fmt::Display) -> HandlerError {
    StatusError::new(
        StatusCode::BAD_REQUEST,
        format!("bad request body: {error}"),
    )
    .into()
}

/// What a handler returns in its `Err` arm, so that it can use `?`.
///
/// It carries a [`BackendError`], which [`IntoResponse`] maps through
/// [`mapped_error`] and so through [`error_parts`], the one place an error
/// becomes a status.
#[derive(Debug)]
pub(crate) enum HandlerError {
    Failure(BackendError),
}

impl From<BackendError> for HandlerError {
    fn from(error: BackendError) -> Self {
        Self::Failure(error)
    }
}

impl From<StatusError> for HandlerError {
    fn from(error: StatusError) -> Self {
        Self::Failure(error.into())
    }
}

impl IntoResponse for HandlerError {
    fn into_response(self) -> Response {
        match self {
            Self::Failure(error) => mapped_error(error),
        }
    }
}

pub(crate) fn is_not_found(error: &BackendError) -> bool {
    matches!(error, BackendError::Store(StoreError::NotFound))
}
