//! The control plane's HTTP router: the JSON API, the dashboard, and the
//! login, link, and access endpoints.

use std::sync::Arc;

use anyhow::Result;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, Response, StatusCode, Uri};
use axum::routing::{get, post};
use bento_types::HostId;

use super::oidc;
use crate::adapters::{
    AccountProvisioner, ApiBackend, ApiStore, AuthAccess, AuthInstanceNames, AuthPairings,
    AuthTokens, AuthUsers, Authenticator, Backend, Console, McpCaller, McpViewers, Starter,
    access_status, operator_predicate,
};
use crate::firewall::Firewall;
use crate::keys::authorized_key_line;
use crate::setup::App;

/// What the router is built over.
pub(super) struct Deps {
    pub(super) manager: Arc<bento_lifecycle::Manager>,
    pub(super) hypervisor: Arc<bento_hypervisor::Client>,
    pub(super) firewall: Arc<Firewall>,
    pub(super) frontend_key: Arc<russh::keys::PrivateKey>,
    pub(super) host_id: HostId,
    pub(super) sampler: Arc<crate::metrics::Sampler>,
}

/// The router, and the session store the caller must sweep: lookup removes
/// an expired session only when its cookie comes back.
pub(super) async fn build(
    app: &App,
    deps: Deps,
) -> Result<(Router, Arc<bento_auth::MemorySessionStore>)> {
    let sessions = Arc::new(bento_auth::MemorySessionStore::new());
    let auth = build_auth(app, &deps, sessions.clone());
    let Deps {
        manager,
        firewall,
        frontend_key,
        host_id,
        sampler,
        ..
    } = deps;

    // The web terminal reuses the frontend key this process already holds.
    let frontend_public = authorized_key_line(frontend_key.public_key(), "bento-frontend")?;
    let guests = bento_sshfront::Server::for_guests(
        Arc::new(app.store.clone()),
        Arc::new(Starter(manager.clone())),
        frontend_key,
        bento_lifecycle::GUEST_USER.to_owned(),
    );
    let lifecycle: Arc<dyn bento_api::Lifecycle> = Arc::new(ApiBackend(Backend {
        manager,
        store: app.store.clone(),
        host_id,
        frontend_key: Some(frontend_public),
        firewall: Some(firewall),
    }));
    let console: Arc<dyn bento_api::Console> = Arc::new(Console(guests));
    // The API is built once for the dashboard and, when the connector is
    // on, once more for its tools. The two differ only in who they believe
    // about the caller.
    let api_config = |auth: Arc<dyn bento_api::Authenticator>| {
        Arc::new(bento_api::Config {
            store: Arc::new(ApiStore(app.store.clone())),
            lifecycle: lifecycle.clone(),
            auth,
            operators: operator_predicate(&app.cfg.operators),
            db_path: app.cfg.db_path.clone(),
            metrics: sampler.clone(),
            console: console.clone(),
            base_domain: app.cfg.base_domain.clone(),
            instance_domain: app.cfg.instance_domain.clone(),
            reserved_names: app.cfg.reserved(),
            defaults: bento_api::CreateDefaults {
                image: app.cfg.default_image().map(str::to_owned),
                vcpu: app.cfg.defaults.vcpu,
                memory_mib: app.cfg.defaults.memory_mib,
                disk_gib: app.cfg.defaults.disk_gib,
            },
            settings: app
                .cfg
                .entries()
                .into_iter()
                .map(|entry| bento_api::Setting {
                    section: entry.section,
                    key: entry.key,
                    value: entry.value,
                })
                .collect(),
        })
    };
    let http = api_config(Arc::new(Authenticator {
        service: auth.clone(),
        store: app.store.clone(),
    }));

    // The MCP connector. Its tools call a copy of the API that
    // is given to it and mounted nowhere.
    let mcp = if app.cfg.mcp.enabled {
        let mcp = bento_mcp::Mcp::new(bento_mcp::Config {
            origin: format!("https://{}", app.cfg.base_domain),
            base_domain: app.cfg.base_domain.clone(),
            instance_domain: app.cfg.instance_domain.clone(),
            store: app.store.clone(),
            viewers: Arc::new(McpViewers {
                service: auth.clone(),
                store: app.store.clone(),
            }),
            api: bento_api::router(api_config(Arc::new(McpCaller {
                store: app.store.clone(),
            }))),
            login_path: "/login".to_owned(),
        })?;
        mcp.spawn_sweeper();
        tracing::info!(url = mcp.url(), "the MCP connector is on");
        Some(mcp)
    } else {
        None
    };

    // The dashboard app assumes a session, so a signed-out visitor is
    // answered by the gate instead.
    let dashboard =
        bento_dashboard::router().layer(axum::middleware::from_fn_with_state(auth.clone(), gate));
    let router = Router::new()
        .merge(bento_api::router(http))
        .merge(auth_routes().with_state(auth))
        .merge(match &mcp {
            Some(mcp) => mcp.dashboard_router(),
            None => bento_mcp::disabled_router(),
        })
        .merge(dashboard);
    // One guard over every route, so a route added later is covered.
    let mut router = bento_api::guard_origin(router, &app.cfg.base_domain);
    // The one exception is the OAuth and MCP endpoints: a
    // client on another origin posts to them, and none of them changes
    // anything on the strength of a cookie.
    if let Some(mcp) = &mcp {
        router = router.merge(mcp.protocol_router());
    }
    // Last, so it covers the connector's routes too.
    Ok((bento_api::refuse_framing(router), sessions))
}

fn build_auth(
    app: &App,
    deps: &Deps,
    sessions: Arc<bento_auth::MemorySessionStore>,
) -> Arc<bento_auth::Service> {
    // The provisioner is what opens signups: without it a login for an
    // unknown identity is refused.
    let provisioner: Option<Arc<dyn bento_auth::Provisioner>> = if app.cfg.oidc.allow_signup {
        Some(Arc::new(AccountProvisioner {
            store: app.store.clone(),
            plan: app.plan,
            networks: Some(deps.hypervisor.clone()),
            firewall: Some(deps.firewall.clone()),
        }))
    } else {
        tracing::warn!("signups are off; only existing accounts can log in");
        None
    };
    let issuer = app.cfg.oidc.issuer.as_deref();
    let auth = Arc::new(bento_auth::Service::new(bento_auth::ServiceConfig {
        base_domain: app.cfg.base_domain.clone(),
        instance_domain: Some(app.cfg.instance_domain.clone()),
        users: Arc::new(AuthUsers(app.store.clone())),
        access: Arc::new(AuthAccess(app.store.clone())),
        tokens: Arc::new(AuthTokens(app.store.clone())),
        sessions,
        instance_names: Some(Arc::new(AuthInstanceNames(app.store.clone()))),
        provisioner,
        pairings: Some(Arc::new(AuthPairings(app.store.clone()))),
        oidc: None,
        session_ttl: bento_auth::DEFAULT_SESSION_TTL,
        login_path: "/login".to_owned(),
        provider_name: Some(provider_name(issuer.unwrap_or_default())),
    }));
    match issuer {
        Some(issuer) => oidc::spawn_discovery(
            auth.clone(),
            oidc::Provider {
                issuer: issuer.to_owned(),
                client_id: app.cfg.oidc.client_id.clone(),
                client_secret: app.cfg.oidc.client_secret.clone(),
                redirect: format!("https://{}/callback", app.cfg.base_domain),
            },
        ),
        None => tracing::warn!("no OIDC issuer configured; dashboard login disabled"),
    }
    auth
}

type Auth = State<Arc<bento_auth::Service>>;

fn auth_routes() -> Router<Arc<bento_auth::Service>> {
    Router::new()
        .route(
            "/access/{uuid}",
            get(
                |State(auth): Auth, AxumPath(uuid): AxumPath<String>, headers: HeaderMap| async move {
                    access_status(&auth, &headers, &uuid).await
                },
            ),
        )
        .route(
            "/login",
            get(|State(auth): Auth, uri: Uri| async move { reply(auth.login_response(&uri)) }),
        )
        .route(
            "/callback",
            get(|State(auth): Auth, headers: HeaderMap, uri: Uri| async move {
                reply(auth.callback_response(&headers, &uri).await)
            }),
        )
        // GET renders the fingerprint and a form; only the POST attaches the
        // key, so nothing that merely follows a link can link one.
        .route(
            "/link/{token}",
            get(
                |State(auth): Auth, AxumPath(token): AxumPath<String>, headers: HeaderMap| async move {
                    reply(auth.link_page_response(&headers, &token).await)
                },
            )
            .post(
                |State(auth): Auth, AxumPath(token): AxumPath<String>, headers: HeaderMap| async move {
                    reply(auth.link_confirm_response(&headers, &token).await)
                },
            ),
        )
        .route(
            "/logout",
            post(|State(auth): Auth, headers: HeaderMap| async move {
                reply(auth.logout_response(&headers).await)
            }),
        )
}

/// Keeps a signed-out visitor out of the dashboard. Assets are public. An
/// HTMX fragment request whose session ended gets a redirect header, so the
/// splash page is not swapped into a corner of the page.
async fn gate(
    State(auth): Auth,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response<Body> {
    if bento_auth::is_dashboard_asset(request.uri().path()) {
        return next.run(request).await;
    }
    match auth.dashboard_gate(request.headers()).await {
        Some(_) if request.headers().contains_key("hx-request") => Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header("hx-redirect", "/")
            .body(Body::empty())
            .expect("static response builds"),
        Some(response) => reply(response),
        None => next.run(request).await,
    }
}

/// The host of the OIDC issuer, for the sign-in button. An issuer that is
/// not a URL is shown as written; an empty one yields no name.
fn provider_name(issuer: &str) -> String {
    issuer
        .parse::<url::Url>()
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| issuer.trim().to_string())
}

fn reply(response: http::Response<String>) -> Response<Body> {
    response.map(Body::from)
}

#[cfg(test)]
mod tests {
    use super::provider_name;

    #[test]
    fn the_provider_is_named_by_its_host() {
        assert_eq!(
            provider_name("https://id.example.org/realm"),
            "id.example.org"
        );
        assert_eq!(provider_name(" not a url "), "not a url");
        assert_eq!(provider_name(""), "");
    }
}
