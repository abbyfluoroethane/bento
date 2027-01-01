//! The MCP connector: lets an AI app act as a user who approved it.

mod oauth;
mod tools;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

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
use sha2::{Digest, Sha256};
use url::Url;

use self::oauth::Consents;
use self::tools::{Caller, Tools};
use crate::api::{App, Error};
use crate::error::refuse;

type TokenCache = RwLock<(u64, HashMap<[u8; 32], (Caller, Instant)>)>;

pub struct Mcp {
    app: Arc<App>,
    origin: String,
    consents: Consents,
    tokens: TokenCache,
}

type Shared = State<Arc<Mcp>>;

impl Mcp {
    fn url(&self) -> String {
        format!("{}/mcp", self.origin)
    }
}

pub fn routers(app: &Arc<App>, api: Router, internal_key: String) -> (Router, Router) {
    if !app.config.mcp.enabled {
        let off = async || Json(json!({ "enabled": false, "url": null }));
        return (Router::new().route("/api/mcp/status", get(off)), Router::new());
    }
    let domain = app.config.base_domain.clone();
    let mcp = Arc::new(Mcp {
        app: Arc::clone(app),
        origin: format!("https://{domain}"),
        consents: Consents::default(),
        tokens: RwLock::default(),
    });
    tracing::info!(url = mcp.url(), "the MCP connector is on");

    let store = Arc::clone(&app.store);
    tokio::spawn(async move {
        loop {
            if let Err(err) = store.sweep_oauth() {
                tracing::warn!("sweeping OAuth records: {err:#}");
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

    let tools = Tools::new(Arc::clone(app), api, internal_key);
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

async fn authenticate(State(mcp): Shared, mut req: Request, next: Next) -> Response {
    let token = req.headers().get(header::AUTHORIZATION).and_then(|v| {
        let (scheme, tok) = v.to_str().ok()?.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then(|| tok.trim().to_owned())
    });
    let store = &mcp.app.store;
    let ver = store.version();
    let caller = token.and_then(|t| {
        let hash: [u8; 32] = Sha256::digest(t.as_bytes()).into();
        let now = Instant::now();
        {
            let cache = mcp.tokens.read().unwrap_or_else(|e| e.into_inner());
            if cache.0 == ver
                && let Some((caller, at)) = cache.1.get(&hash)
                && now.duration_since(*at) < Duration::from_secs(30)
            {
                return Some(caller.clone());
            }
        }
        let (user, client) = oauth::authenticate(store, &t).ok().flatten()?;
        let caller = Caller { user: store.user(user).ok()?, client };
        let mut cache = mcp.tokens.write().unwrap_or_else(|e| e.into_inner());
        if cache.0 != ver || cache.1.len() >= 256 {
            cache.0 = ver;
            cache.1.clear();
        }
        cache.1.insert(hash, (caller.clone(), now));
        Some(caller)
    });
    let Some(caller) = caller else {
        let challenge = [(
            header::WWW_AUTHENTICATE,
            format!(
                "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",
                mcp.origin
            ),
        )];
        return (
            StatusCode::UNAUTHORIZED,
            challenge,
            Json(json!({ "error": "sign in to use this MCP server" })),
        )
            .into_response();
    };
    req.extensions_mut().insert(caller);
    next.run(req).await
}

fn expired() -> Error {
    refuse(404, "This request has expired. Start the connection again from your app.").into()
}

fn host_of(uri: &str) -> String {
    Url::parse(uri).ok().map_or_else(|| uri.to_owned(), |u| u.authority().to_owned())
}

async fn status(State(mcp): Shared) -> Json<Value> {
    Json(json!({ "enabled": true, "url": mcp.url() }))
}

async fn show_request(
    State(mcp): Shared,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, Error> {
    let user = mcp.app.auth.user(&headers)?;
    let consent = mcp.consents.get(&id, user.id).ok_or_else(expired)?;
    let app = oauth::App::load(&mcp.app.store, &consent.client)?;
    Ok(Json(json!({
        "client_name": app.and_then(|a| a.name),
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
    let user = mcp.app.auth.user(&headers)?;
    let redirect =
        oauth::answer(&mcp.app.store, &mcp.consents, &mcp.origin, &id, user.id, reply.approve)?;
    tracing::info!(user = %user.name, approve = reply.approve, "an MCP app was answered");
    Ok(Json(json!({ "redirect": redirect.ok_or_else(expired)? })))
}

async fn apps(State(mcp): Shared, headers: HeaderMap) -> Result<Json<Value>, Error> {
    let user = mcp.app.auth.user(&headers)?;
    let store = &mcp.app.store;
    let mut since = BTreeMap::<String, i64>::new();
    for rec in store.oauth_of("refresh", &user.id.to_string())? {
        let at = oauth::established_at(&rec.body)?;
        since.entry(rec.client.unwrap_or_default()).and_modify(|f| *f = at.min(*f)).or_insert(at);
    }
    let mut apps = Vec::with_capacity(since.len());
    for (client, connected_at) in since {
        let app = oauth::App::load(store, &client)?;
        apps.push(json!({
            "client_id": client,
            "redirect_host": app.as_ref().and_then(|a| a.redirect_uris.first()).map(|u| host_of(u)),
            "name": app.and_then(|a| a.name),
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
    let user = mcp.app.auth.user(&headers)?;
    if mcp.app.store.revoke_app(&user.id.to_string(), &client)? == 0 {
        return Err(refuse(404, "That app is not connected.").into());
    }
    tracing::info!(user = %user.name, client, "an MCP app was disconnected");
    Ok(StatusCode::NO_CONTENT)
}
