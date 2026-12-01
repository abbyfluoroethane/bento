//! The control plane's HTTP surface: the JSON API and the server-rendered
//! dashboard (SPEC section 14).
//!
//! The dashboard exposes every operation represented by its section 15
//! controls, so the API carries instance CRUD and lifecycle actions, rename,
//! resize, port, visibility, shares, images, SSH keys, whoami, and the database
//! download of SPEC 12.1. The pages in [`pages`] render the same operations
//! as HTML over the same adapters; both routers share one [`Config`].

mod instances;
mod interfaces;
mod misc;
mod origin;
mod pages;
mod placeholder;

pub(crate) use instances::*;
pub use interfaces::*;
pub(crate) use misc::*;
pub use origin::guard_origin;
pub use pages::router as pages;
pub use placeholder::PlaceholderMetrics;

#[cfg(test)]
pub(crate) mod tests;

use std::error::Error as StdError;
use std::sync::Arc;

#[cfg(test)]
use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{HeaderValue, Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post};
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

    /// Gates the operator-only database download (SPEC 12.1). `None` denies
    /// everyone.
    pub is_operator: Option<OperatorPredicate>,

    /// The documented database path shown to operators (SPEC 12.1).
    pub db_path: String,

    /// Resource measurements behind the dashboard charts.
    pub metrics: Arc<dyn Metrics>,
    /// Joins the web terminal to a guest shell (SPEC 14.6).
    pub console: Arc<dyn Console>,
    /// The control plane's domain, for the SSH hints the pages show.
    pub base_domain: String,
    /// The domain an instance publishes under, for the `name.<domain>` URLs
    /// the pages show (SPEC 7.1).
    pub instance_domain: String,
    /// Names an instance may not take (SPEC 7.4).
    pub reserved_names: Vec<String>,
    /// The operator defaults a new instance starts from (SPEC 15 `new`).
    pub defaults: CreateDefaults,
}

#[derive(Clone)]
pub(crate) struct AppState(pub(crate) Arc<Config>);

/// Builds the `/api/` router. It carries every route under its full `/api`
/// path and can therefore be merged directly with the pages router and
/// `bento_dashboard::router()`.
pub fn router(config: Arc<Config>) -> Router {
    let state = AppState(config);
    let routes = Router::new()
        .route("/api/whoami", get(handle_whoami))
        .route("/api/instances", get(list_instances).post(create_instance))
        .route(
            "/api/instances/{uuid}",
            get(get_instance).delete(delete_instance),
        )
        .route("/api/instances/{uuid}/start", post(start_instance))
        .route("/api/instances/{uuid}/stop", post(stop_instance))
        .route("/api/instances/{uuid}/restart", post(restart_instance))
        .route("/api/instances/{uuid}/rename", post(rename_instance))
        .route("/api/instances/{uuid}/resize", post(resize_instance))
        .route("/api/instances/{uuid}/port", post(set_port))
        .route("/api/instances/{uuid}/visibility", post(set_visibility))
        .route(
            "/api/instances/{uuid}/shares",
            get(list_shares).post(add_share),
        )
        .route("/api/instances/{uuid}/shares/{user}", delete(remove_share))
        .route("/api/images", get(list_images))
        .route("/api/ssh-keys", get(list_ssh_keys).post(add_ssh_key))
        .route("/api/ssh-keys/{id}", delete(delete_ssh_key))
        .route("/api/db.sqlite", get(dump_db))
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
        .map_err(|_| HandlerError::Failure(Box::new(StoreError::NotFound)))
}

async fn not_found() -> Response {
    error_response(StatusCode::NOT_FOUND, "not found")
}

#[derive(Debug, Serialize, Deserialize)]
struct ErrorBody {
    error: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    cooldown_seconds: i64,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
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
pub(crate) fn error_parts(error: &BoxError) -> (StatusCode, String) {
    if let Some(store_error) = find_error::<StoreError>(error.as_ref()) {
        return match store_error {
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
                    pages::cooldown_text(remaining.as_secs())
                ),
            ),
        };
    }
    if let Some(status_error) = find_error::<StatusError>(error.as_ref()) {
        return (status_error.http_status(), status_error.to_string());
    }
    // A 500 is a server fault. Log it here, the one place every handler
    // passes through, so the journal holds the cause the client saw.
    // Display names one layer. The client and the journal get the chain.
    let message = bento_types::error_chain(error.as_ref());
    tracing::error!(error = %message, "request failed with 500");
    (StatusCode::INTERNAL_SERVER_ERROR, message)
}

pub(crate) fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    json_response(
        status,
        &ErrorBody {
            error: message.into(),
            cooldown_seconds: 0,
        },
    )
}

fn find_error<'a, E: StdError + 'static>(error: &'a (dyn StdError + 'static)) -> Option<&'a E> {
    let mut current = Some(error);
    while let Some(candidate) = current {
        if let Some(found) = candidate.downcast_ref::<E>() {
            return Some(found);
        }
        current = candidate.source();
    }
    None
}

/// Maps persistence and lifecycle failures to the established HTTP contract.
pub(crate) fn mapped_error(error: BoxError) -> Response {
    if let Some(store_error) = find_error::<StoreError>(error.as_ref())
        && let StoreError::NameCooldown { remaining, .. } = store_error
    {
        return json_response(
            StatusCode::CONFLICT,
            &ErrorBody {
                error: store_error.to_string(),
                cooldown_seconds: remaining.as_secs() as i64,
            },
        );
    }
    // JSON and HTML use one status decision. This keeps the fleet gate at
    // HTTP 409 in both paths (MULTI-NODE 13.2).
    let (status, message) = error_parts(&error);
    error_response(status, message)
}

pub(crate) use bento_types::{BAD_NAME, valid_name};

/// The refusal for a name the operator reserved (SPEC 7.4). A reserved name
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
/// The JSON handlers carry a [`BoxError`], which [`IntoResponse`] maps
/// through [`mapped_error`] and so through [`error_parts`], the one place
/// an error becomes a status. The page handlers carry a page they already
/// rendered, such as an error inside the dashboard shell.
#[derive(Debug)]
pub(crate) enum HandlerError {
    Failure(BoxError),
    Page(Box<Response>),
}

impl From<BoxError> for HandlerError {
    fn from(error: BoxError) -> Self {
        Self::Failure(error)
    }
}

impl From<StatusError> for HandlerError {
    fn from(error: StatusError) -> Self {
        Self::Failure(Box::new(error))
    }
}

impl From<Response> for HandlerError {
    fn from(response: Response) -> Self {
        Self::Page(Box::new(response))
    }
}

impl IntoResponse for HandlerError {
    fn into_response(self) -> Response {
        match self {
            Self::Failure(error) => mapped_error(error),
            Self::Page(response) => *response,
        }
    }
}

pub(crate) fn is_not_found(error: &BoxError) -> bool {
    matches!(
        find_error::<StoreError>(error.as_ref()),
        Some(StoreError::NotFound)
    )
}
