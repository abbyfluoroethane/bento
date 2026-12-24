//! The MCP connector: an OAuth 2.1 authorization server
//! and an MCP endpoint, both served by `bentod serve`.
//!
//! An MCP client such as Claude connects to `https://<base_domain>/mcp`.
//! It registers itself, sends the person to Bento to approve it, and gets a
//! token that acts as that person. Its tools then make the same API
//! requests the dashboard makes.
//!
//! Two routers come out of [`Mcp`]:
//!
//! * [`Mcp::protocol_router`] is what clients speak to: the OAuth
//!   endpoints and `/mcp`. Nothing in it takes authority from a cookie
//!   except the authorization endpoint, which only reads, so it sits
//!   outside the dashboard's origin check. A client on another origin has
//!   to be able to post to the token endpoint.
//! * [`Mcp::dashboard_router`] is what the dashboard's own pages call: the
//!   consent decision and the Connected apps list. It acts on the session
//!   cookie and belongs inside the origin check.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use oauth_as::client::ClientId;
use oauth_as::store::{RevocationWindow, Storage};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::{Deserialize, Serialize};
use serde_json::json;

mod consent;
mod oauth;
mod storage;
#[cfg(test)]
mod tests;
mod tools;

pub use oauth::Error;
pub use storage::{Grant, SqliteStorage};

use consent::Consents;
use tools::{Caller, Tools};

/// Names the account for the private copy of the JSON API that the tools
/// call. The value is the account's id. The copy is never served, so the
/// header is only ever set here.
pub const USER_HEADER: &str = "x-bento-mcp-user";

/// The path of the MCP endpoint.
pub const MCP_PATH: &str = "/mcp";

/// A Bento account, as far as this crate needs one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewer {
    pub id: i64,
    pub name: String,
}

/// How this crate learns who someone is.
#[async_trait::async_trait]
pub trait Viewers: Send + Sync {
    /// The account signed in to the dashboard in this browser, from the
    /// session cookie and nothing else. A bearer token does not count: the
    /// consent step must be a person at the dashboard.
    async fn session(&self, headers: &HeaderMap) -> Option<Viewer>;
    /// The account with this id, if it still exists.
    async fn by_id(&self, id: i64) -> Option<Viewer>;
}

pub struct Config {
    /// The dashboard's origin, such as `https://bento.example.org`. The
    /// issuer and every advertised URL are built from it, never from a
    /// request. It is `https` everywhere but a development server.
    pub origin: String,
    /// The dashboard's host, for the `ssh` command a tool shows.
    pub base_domain: String,
    pub instance_domain: String,
    pub store: bento_store::Store,
    pub viewers: Arc<dyn Viewers>,
    /// The JSON API with an authenticator that trusts [`USER_HEADER`].
    /// It must not be mounted anywhere.
    pub api: Router,
    /// Where a person who is not signed in is sent, with `?next=`.
    pub login_path: String,
}

struct Inner {
    base_url: String,
    mcp_url: String,
    login_path: String,
    viewers: Arc<dyn Viewers>,
    storage: SqliteStorage,
    server: Arc<oauth::Server>,
    service: oauth::Service,
    consents: Arc<Consents>,
    tools: Tools,
    allowed_host: String,
}

#[derive(Clone)]
pub struct Mcp {
    inner: Arc<Inner>,
}

impl Mcp {
    pub fn new(config: Config) -> Result<Self, Error> {
        let base_url = config.origin.trim_end_matches('/').to_owned();
        // The `Host` the MCP endpoint answers to: the origin's authority.
        let allowed_host = base_url
            .split_once("://")
            .map_or(base_url.as_str(), |(_, authority)| authority)
            .to_owned();
        let mcp_url = format!("{base_url}{MCP_PATH}");
        let storage = SqliteStorage::new(config.store);
        let consents = Arc::new(Consents::default());
        let (server, service) =
            oauth::build(&base_url, &mcp_url, storage.clone(), consents.clone())?;
        Ok(Self {
            inner: Arc::new(Inner {
                tools: Tools::new(config.api, config.base_domain, config.instance_domain),
                allowed_host,
                base_url,
                mcp_url,
                login_path: config.login_path,
                viewers: config.viewers,
                storage,
                server,
                service,
                consents,
            }),
        })
    }

    /// The URL a person gives their MCP client.
    pub fn url(&self) -> &str {
        &self.inner.mcp_url
    }

    /// Removes expired codes, tokens and revocation marks once a minute.
    /// Nothing else does: the library runs nothing on a timer.
    pub fn spawn_sweeper(&self) -> tokio::task::JoinHandle<()> {
        let storage = self.inner.storage.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            loop {
                ticker.tick().await;
                match storage.sweep_expired(SystemTime::now()).await {
                    Ok(0) => {}
                    Ok(removed) => tracing::debug!(removed, "expired OAuth records removed"),
                    // A failed sweep is retried at the next tick and never
                    // ends the task.
                    Err(error) => tracing::warn!(%error, "the OAuth sweep failed"),
                }
            }
        })
    }

    /// The OAuth endpoints and the MCP endpoint. See the crate docs for
    /// why this sits outside the origin check.
    pub fn protocol_router(&self) -> Router {
        let inner = self.inner.clone();
        let tools = inner.tools.clone();
        let transport = StreamableHttpService::new(
            move || Ok(tools.clone()),
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default()
                // No session to keep: each request carries its token.
                .with_legacy_session_mode(false)
                .with_json_response(true)
                .with_allowed_hosts([inner.allowed_host.clone()]),
        );
        let mcp = Router::new()
            .route_service(MCP_PATH, transport)
            .layer(middleware::from_fn_with_state(inner.clone(), bearer));
        Router::new()
            .route(
                "/.well-known/oauth-authorization-server",
                any(oauth_endpoint),
            )
            .route("/oauth/{*rest}", any(oauth_endpoint))
            .route(
                "/.well-known/oauth-protected-resource",
                get(resource_metadata),
            )
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                get(resource_metadata),
            )
            .with_state(inner)
            .merge(mcp)
    }

    /// What the dashboard's pages call. It acts on the session cookie, so
    /// it belongs inside the origin check.
    pub fn dashboard_router(&self) -> Router {
        Router::new()
            .route("/api/mcp/status", get(status))
            .route(
                "/api/mcp/requests/{id}",
                get(show_request).post(answer_request),
            )
            .route("/api/mcp/apps", get(list_apps))
            .route(
                "/api/mcp/apps/{client_id}",
                axum::routing::delete(revoke_app),
            )
            .with_state(self.inner.clone())
    }
}

/// What the dashboard is told when the connector is off (`[mcp] enabled`).
pub fn disabled_router() -> Router {
    Router::new().route(
        "/api/mcp/status",
        get(|| async { Json(json!({ "enabled": false, "url": null })) }),
    )
}

type Shared = State<Arc<Inner>>;

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

// ------------------------------------------------------------ OAuth endpoints

/// The most a registration or token request may send.
const OAUTH_BODY_LIMIT: usize = 64 * 1024;

/// Bento has one scope and one protected resource, and a connected app
/// acts as the person who approved it either way. Clients differ in what
/// they ask for: some name a scope of their own, some name none, and the
/// resource may be written with or without a trailing slash. The library
/// would refuse each of those. So what a client asked for is replaced
/// with the one thing there is to ask for, which cannot widen anything.
fn only_scope_and_resource(pairs: &str, mcp_url: &str, with_scope: bool) -> String {
    let mut kept: Vec<String> = pairs
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let key = pair.split_once('=').map_or(*pair, |(key, _)| key);
            !matches!(key, "scope" | "resource")
        })
        .map(str::to_owned)
        .collect();
    if with_scope {
        kept.push(format!("scope={}", oauth::SCOPE));
    }
    kept.push(format!(
        "resource={}",
        percent_encoding::utf8_percent_encode(mcp_url, percent_encoding::NON_ALPHANUMERIC)
    ));
    kept.join("&")
}

/// Rewrites the body of a registration or token request. A body that
/// cannot be read as what the endpoint takes goes to the library as it
/// came, and the library says what is wrong with it. `None` is a body
/// over the limit.
async fn normalized_body(inner: &Inner, request: Request) -> Option<Request> {
    let register = request.uri().path() == "/oauth/register";
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, OAUTH_BODY_LIMIT).await.ok()?;
    let rewritten = if register {
        match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(serde_json::Value::Object(mut metadata)) => {
                metadata.insert("scope".to_owned(), json!(oauth::SCOPE));
                Some(serde_json::Value::Object(metadata).to_string().into_bytes())
            }
            _ => None,
        }
    } else {
        std::str::from_utf8(&bytes)
            .ok()
            .map(|form| only_scope_and_resource(form, &inner.mcp_url, false).into_bytes())
    };
    let mut parts = parts;
    let body = rewritten.unwrap_or_else(|| bytes.to_vec());
    // The length the client sent is the length of the body it sent.
    parts.headers.remove(header::CONTENT_LENGTH);
    Some(Request::from_parts(parts, Body::from(body)))
}

/// Every OAuth endpoint is the library's. This decides who the request's
/// person is, which the library cannot, and settles scope and resource.
async fn oauth_endpoint(State(inner): Shared, mut request: Request) -> Response {
    // Whatever a client sent under this name is not ours.
    request.headers_mut().remove(oauth::SUBJECT_HEADER);

    let path = request.uri().path().to_owned();
    if path == "/oauth/authorize" && request.method() == Method::GET {
        let query = only_scope_and_resource(
            request.uri().query().unwrap_or_default(),
            &inner.mcp_url,
            true,
        );
        let back = format!("{path}?{query}");
        let Some(viewer) = inner.viewers.session(request.headers()).await else {
            // Sign in first, and come back to this same request.
            let next =
                percent_encoding::utf8_percent_encode(&back, percent_encoding::NON_ALPHANUMERIC);
            return see_other(&format!("{}?next={next}", inner.login_path));
        };
        match back.parse::<http::Uri>() {
            Ok(uri) => *request.uri_mut() = uri,
            Err(_) => return error(StatusCode::BAD_REQUEST, "the request could not be read"),
        }
        if let Ok(value) = HeaderValue::from_str(&viewer.id.to_string()) {
            request.headers_mut().insert(oauth::SUBJECT_HEADER, value);
        }
    } else if request.method() == Method::POST
        && matches!(path.as_str(), "/oauth/register" | "/oauth/token")
    {
        request = match normalized_body(&inner, request).await {
            Some(request) => request,
            None => return error(StatusCode::PAYLOAD_TOO_LARGE, "the request is too large"),
        };
    }
    let response = inner.service.handle(request).await;
    response.map(|body| Body::from(body.into_bytes()))
}

fn see_other(location: &str) -> Response {
    let mut response = StatusCode::SEE_OTHER.into_response();
    if let Ok(value) = HeaderValue::from_str(location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// RFC 9728: tells a client which authorization server guards `/mcp`.
async fn resource_metadata(State(inner): Shared) -> Response {
    Json(json!({
        "resource": inner.mcp_url,
        "authorization_servers": [inner.base_url],
        "scopes_supported": [oauth::SCOPE],
        "bearer_methods_supported": ["header"],
        "resource_name": "Bento",
    }))
    .into_response()
}

// ---------------------------------------------------------------- the MCP gate

impl Inner {
    /// The account behind an access token, or `None` for a token that is
    /// unknown, expired, issued for another resource, or whose account is
    /// gone.
    async fn caller(&self, token: &str) -> Option<Caller> {
        let issued = match self.storage.get_token(token).await {
            Ok(issued) => issued?,
            Err(error) => {
                tracing::error!(%error, "an access token could not be looked up");
                return None;
            }
        };
        if issued.expires_at <= SystemTime::now() {
            return None;
        }
        // A token asked for some other resource is not for this endpoint.
        // One that named none predates the client sending the parameter.
        if !issued.resource.is_empty() && !issued.resource.contains(&self.mcp_url) {
            return None;
        }
        let id: i64 = issued.subject.as_deref()?.parse().ok()?;
        let viewer = self.viewers.by_id(id).await?;
        Some(Caller {
            id: viewer.id,
            name: viewer.name,
            client: issued.client_id.as_str().to_owned(),
        })
    }

    /// The 401 that starts a client's authorization (RFC 9728 section 5.1).
    fn challenge(&self) -> Response {
        let mut response = error(StatusCode::UNAUTHORIZED, "sign in to use this MCP server");
        let value = format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",
            self.base_url
        );
        if let Ok(value) = HeaderValue::from_str(&value) {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, value);
        }
        response
    }
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty()).then(|| token.trim())
}

async fn bearer(State(inner): Shared, mut request: Request, next: Next) -> Response {
    let caller = match bearer_token(request.headers()) {
        Some(token) => inner.caller(token).await,
        None => None,
    };
    let Some(caller) = caller else {
        return inner.challenge();
    };
    request.extensions_mut().insert(caller);
    next.run(request).await
}

// ------------------------------------------------------- the dashboard's calls

async fn status(State(inner): Shared) -> Response {
    Json(json!({ "enabled": true, "url": inner.mcp_url })).into_response()
}

fn sign_in_first() -> Response {
    error(StatusCode::UNAUTHORIZED, "sign in first")
}

/// The host a client would be sent back to. The client chose its own name,
/// so this is the part of a request a person can rely on.
fn host_of(uri: &str) -> String {
    uri.parse::<http::Uri>()
        .ok()
        .and_then(|parsed| parsed.authority().map(|a| a.as_str().to_owned()))
        .unwrap_or_else(|| uri.to_owned())
}

#[derive(Serialize)]
struct RequestJson {
    client_name: Option<String>,
    client_id: String,
    redirect_host: String,
    user: String,
}

async fn show_request(
    State(inner): Shared,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let Some(viewer) = inner.viewers.session(&headers).await else {
        return sign_in_first();
    };
    let Some(pending) = inner.consents.get(&id, &viewer.id.to_string()) else {
        return error(
            StatusCode::NOT_FOUND,
            "This request has expired. Start the connection again from your app.",
        );
    };
    let client = inner
        .server
        .store()
        .get_client(&ClientId::new(pending.client_id.clone()))
        .await
        .ok()
        .flatten();
    Json(RequestJson {
        client_name: client.and_then(|c| c.name.clone()),
        client_id: pending.client_id,
        redirect_host: host_of(&pending.redirect_uri),
        user: viewer.name,
    })
    .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    approve: bool,
}

async fn answer_request(
    State(inner): Shared,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(answer): Json<Answer>,
) -> Response {
    let Some(viewer) = inner.viewers.session(&headers).await else {
        return sign_in_first();
    };
    match inner
        .consents
        .answer(&id, &viewer.id.to_string(), answer.approve)
    {
        Some(return_to) => {
            tracing::info!(user = %viewer.name, approve = answer.approve, "an MCP client was answered");
            Json(json!({ "redirect": return_to })).into_response()
        }
        None => error(
            StatusCode::NOT_FOUND,
            "This request has expired. Start the connection again from your app.",
        ),
    }
}

#[derive(Serialize)]
struct AppJson {
    client_id: String,
    name: Option<String>,
    redirect_host: Option<String>,
    connected_at: i64,
}

async fn list_apps(State(inner): Shared, headers: HeaderMap) -> Response {
    let Some(viewer) = inner.viewers.session(&headers).await else {
        return sign_in_first();
    };
    match inner.storage.grants(&viewer.id.to_string()).await {
        Ok(grants) => Json(json!({
            "apps": grants
                .into_iter()
                .map(|grant| AppJson {
                    redirect_host: grant.redirect_uris.first().map(|uri| host_of(uri)),
                    client_id: grant.client_id,
                    name: grant.client_name,
                    connected_at: grant.connected_at,
                })
                .collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(failure) => {
            tracing::error!(error = %failure, "the connected apps could not be listed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load connected apps.",
            )
        }
    }
}

async fn revoke_app(
    State(inner): Shared,
    headers: HeaderMap,
    Path(client_id): Path<String>,
) -> Response {
    let Some(viewer) = inner.viewers.session(&headers).await else {
        return sign_in_first();
    };
    // The mark a revocation leaves must outlive anything issued before it.
    let now = SystemTime::now();
    let window = RevocationWindow {
        recorded_at: now,
        until: now + oauth::REFRESH_TOKEN_TTL,
    };
    match inner
        .storage
        .revoke_grants(&viewer.id.to_string(), &client_id, window)
        .await
    {
        Ok(0) => error(StatusCode::NOT_FOUND, "That app is not connected."),
        Ok(_) => {
            tracing::info!(user = %viewer.name, client = %client_id, "an MCP client was disconnected");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(failure) => {
            tracing::error!(error = %failure, "an app could not be disconnected");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to disconnect the app.",
            )
        }
    }
}
