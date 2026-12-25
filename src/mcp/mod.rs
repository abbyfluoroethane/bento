//! The MCP connector: lets an AI app act as a user who approved it. The app
//! signs in through [`oauth`] and then calls [`tools`], which are clients of
//! the same API as the dashboard.

mod oauth;
mod tools;

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use self::oauth::Consents;
use self::tools::{Caller, Tools};
use crate::api::{App, Error};
use crate::error::refuse;
use crate::types::User;

pub struct Mcp {
    app: Arc<App>,
    /// `https://<base_domain>`, which is also the OAuth issuer.
    origin: String,
    consents: Consents,
}

type Shared = State<Arc<Mcp>>;

impl Mcp {
    fn url(&self) -> String {
        format!("{}/mcp", self.origin)
    }
}

/// The routes for the dashboard, and the routes for apps. Apps are not
/// browsers on our own pages, so theirs must not go behind the origin check.
pub fn routers(app: &Arc<App>, api: Router, internal_key: String) -> (Router, Router) {
    if !app.config.mcp.enabled {
        let off = async || Json(json!({ "enabled": false, "url": null }));
        return (Router::new().route("/api/mcp/status", get(off)), Router::new());
    }
    let domain = app.config.base_domain.clone();
    let origin = format!("https://{domain}");
    let mcp = Arc::new(Mcp { app: Arc::clone(app), origin, consents: Consents::default() });
    tracing::info!(url = mcp.url(), "the MCP connector is on");

    let store = Arc::clone(&app.store);
    tokio::spawn(async move {
        loop {
            if let Err(error) = store.sweep_oauth() {
                tracing::warn!("sweeping OAuth records: {error:#}");
            }
            tokio::time::sleep(Duration::from_secs(10 * 60)).await;
        }
    });

    let dashboard = Router::new()
        .route("/api/mcp/status", get(status))
        .route("/api/mcp/requests/{id}", get(show_request).post(answer_request))
        .route("/api/mcp/apps", get(apps))
        .route("/api/mcp/apps/{client}", delete(disconnect))
        .with_state(Arc::clone(&mcp));

    let tools = Tools::new(api, internal_key, &app.config);
    let transport = StreamableHttpService::new(
        move || Ok(tools.clone()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_allowed_hosts([domain]),
    );
    let connector = Router::new()
        .route_service("/mcp", transport)
        .layer(middleware::from_fn_with_state(Arc::clone(&mcp), authenticate));
    let protocol = Router::new()
        .route("/.well-known/oauth-authorization-server", get(oauth::metadata))
        .route("/.well-known/oauth-protected-resource", get(oauth::resource_metadata))
        .route("/.well-known/oauth-protected-resource/mcp", get(oauth::resource_metadata))
        .route("/oauth/register", post(oauth::register))
        .route("/oauth/authorize", get(oauth::authorize))
        .route("/oauth/token", post(oauth::token))
        .route("/oauth/revoke", post(oauth::revoke))
        .with_state(mcp)
        .merge(connector);
    (dashboard, protocol)
}

/// Lets a request with a valid access token through, as its user.
async fn authenticate(State(mcp): Shared, mut request: Request, next: Next) -> Response {
    let token = request.headers().get(header::AUTHORIZATION).and_then(|value| {
        let (scheme, token) = value.to_str().ok()?.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then(|| token.trim().to_owned())
    });
    let store = &mcp.app.store;
    let caller = token
        .and_then(|token| oauth::authenticate(store, &token).ok().flatten())
        .and_then(|(user, client)| Some(Caller { user: store.user(user).ok()?, client }));
    let Some(caller) = caller else {
        let metadata = format!("{}/.well-known/oauth-protected-resource/mcp", mcp.origin);
        let challenge =
            [(header::WWW_AUTHENTICATE, format!("Bearer resource_metadata=\"{metadata}\""))];
        let body = Json(json!({ "error": "sign in to use this MCP server" }));
        return (StatusCode::UNAUTHORIZED, challenge, body).into_response();
    };
    request.extensions_mut().insert(caller);
    next.run(request).await
}

// ---------------------------------------------------- dashboard routes

fn signed_in(mcp: &Mcp, headers: &HeaderMap) -> Result<User, Error> {
    Ok(mcp.app.auth.user(headers)?)
}

fn expired() -> Error {
    refuse(404, "This request has expired. Start the connection again from your app.").into()
}

fn host_of(uri: &str) -> String {
    Url::parse(uri).ok().map_or_else(|| uri.to_owned(), |url| url.authority().to_owned())
}

async fn status(State(mcp): Shared) -> Json<Value> {
    Json(json!({ "enabled": true, "url": mcp.url() }))
}

async fn show_request(
    State(mcp): Shared,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, Error> {
    let user = signed_in(&mcp, &headers)?;
    let consent = mcp.consents.get(&id, user.id).ok_or_else(expired)?;
    let app = oauth::App::load(&mcp.app.store, &consent.client)?;
    Ok(Json(json!({
        "client_name": app.and_then(|app| app.name),
        "client_id": consent.client,
        "redirect_host": host_of(&consent.redirect_uri),
        "user": user.name,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    approve: bool,
}

async fn answer_request(
    State(mcp): Shared,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(reply): Json<Reply>,
) -> Result<Json<Value>, Error> {
    let user = signed_in(&mcp, &headers)?;
    let store = &mcp.app.store;
    let redirect = oauth::answer(store, &mcp.consents, &mcp.origin, &id, user.id, reply.approve)?;
    tracing::info!(user = %user.name, approve = reply.approve, "an MCP app was answered");
    Ok(Json(json!({ "redirect": redirect.ok_or_else(expired)? })))
}

async fn apps(State(mcp): Shared, headers: HeaderMap) -> Result<Json<Value>, Error> {
    let user = signed_in(&mcp, &headers)?;
    let store = &mcp.app.store;
    // When each app was first connected.
    let mut since = std::collections::BTreeMap::<String, i64>::new();
    for record in store.oauth_of("refresh", &user.id.to_string())? {
        let body: Value = serde_json::from_str(&record.body)?;
        let at = body["grant_established_at"]["secs_since_epoch"].as_i64().unwrap_or_default();
        let first = since.entry(record.client.unwrap_or_default()).or_insert(at);
        *first = at.min(*first);
    }
    let mut apps = Vec::new();
    for (client, connected_at) in since {
        let app = oauth::App::load(store, &client)?;
        apps.push(json!({
            "client_id": client,
            "redirect_host": app.as_ref().and_then(|app| app.redirect_uris.first()).map(|uri| host_of(uri)),
            "name": app.and_then(|app| app.name),
            "connected_at": connected_at,
        }));
    }
    Ok(Json(json!({ "apps": apps })))
}

async fn disconnect(
    State(mcp): Shared,
    headers: HeaderMap,
    Path(client): Path<String>,
) -> Result<StatusCode, Error> {
    let user = signed_in(&mcp, &headers)?;
    if mcp.app.store.revoke_app(&user.id.to_string(), &client)? == 0 {
        return Err(refuse(404, "That app is not connected.").into());
    }
    tracing::info!(user = %user.name, client, "an MCP app was disconnected");
    Ok(StatusCode::NO_CONTENT)
}
