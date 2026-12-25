//! Who is asking.
//!
//! A browser signs in with OIDC and holds a session cookie. Other parts of
//! Bento (the SSH command line, the MCP connector, the operator commands) act
//! for a user with the internal key, which only this deployment's processes
//! can compute. Sessions live in memory: after a restart the provider signs
//! people in again without asking.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::Deserialize;

use crate::config::Config;
use crate::error::{Refusal, Result, refuse};
use crate::oidc::Provider;
use crate::pages;
use crate::store::Store;
use crate::types::{Access, Time, User, UserId, VmId, random_token, secret_hash};

const SESSION: &str = "bento_session";
const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
/// The login in progress: state, nonce, whether it is silent, and where to go.
const LOGIN: &str = "bento_login";
/// Set after a silent login failed, so that the next page does not try again.
const PROBED: &str = "bento_sso_probed";
const LOGIN_TTL: Duration = Duration::from_secs(10 * 60);

pub const INTERNAL_KEY: &str = "x-bento-internal";
pub const INTERNAL_USER: &str = "x-bento-user";

pub struct Auth {
    config: Arc<Config>,
    store: Arc<Store>,
    provider: OnceLock<Provider>,
    sessions: Mutex<HashMap<String, (UserId, Time)>>,
    /// The hash of the internal key. Comparing hashes takes the same time for
    /// every wrong guess.
    internal: String,
}

impl Auth {
    pub fn new(config: Arc<Config>, store: Arc<Store>, internal_key: &str) -> Arc<Self> {
        let auth = Arc::new(Self {
            config,
            store,
            provider: OnceLock::new(),
            sessions: Mutex::default(),
            internal: secret_hash(internal_key),
        });
        match auth.config.oidc.issuer.clone() {
            Some(issuer) => drop(tokio::spawn(Arc::clone(&auth).discover(issuer))),
            None => tracing::warn!("no oidc.issuer is configured, so nobody can sign in"),
        }
        auth
    }

    /// Finds the provider, however long it takes to come up.
    async fn discover(self: Arc<Self>, issuer: String) {
        let oidc = &self.config.oidc;
        loop {
            let redirect = format!("https://{}/callback", self.config.base_domain);
            match Provider::discover(&issuer, &oidc.client_id, &oidc.client_secret, redirect).await
            {
                Ok(provider) => {
                    tracing::info!(issuer, "sign-in is ready");
                    let _ = self.provider.set(provider);
                    return;
                }
                Err(error) => {
                    tracing::warn!(issuer, "OIDC discovery failed, trying again: {error:#}")
                }
            }
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
    }

    pub fn is_operator(&self, user: &User) -> bool {
        self.config.operators.contains(&user.name)
    }

    /// Whether another part of Bento sent this.
    pub fn is_internal(&self, headers: &HeaderMap) -> bool {
        headers
            .get(INTERNAL_KEY)
            .and_then(|key| key.to_str().ok())
            .is_some_and(|key| secret_hash(key) == self.internal)
    }

    pub fn user(&self, headers: &HeaderMap) -> Result<User> {
        let id = if self.is_internal(headers) {
            let id = headers.get(INTERNAL_USER).and_then(|id| id.to_str().ok()?.parse().ok());
            id.map(UserId)
        } else {
            self.session(headers)
        };
        id.and_then(|id| self.store.user(id).ok()).ok_or_else(|| refuse(401, "unauthorized"))
    }

    fn session(&self, headers: &HeaderMap) -> Option<UserId> {
        let token = cookie(headers, SESSION)?;
        let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let (user, expires) = sessions.get(&token)?;
        (*expires > Time::now()).then_some(*user)
    }

    /// The domain that covers the dashboard and every VM's website, so that
    /// one session opens both.
    fn cookie_domain(&self) -> String {
        let (base, instance) = (&self.config.base_domain, &self.config.instance_domain);
        let shared: Vec<&str> = base
            .rsplit('.')
            .zip(instance.rsplit('.'))
            .take_while(|(a, b)| a == b)
            .map(|(label, _)| label)
            .collect();
        match shared.len() {
            // One label is a whole top-level domain.
            0 | 1 => base.clone(),
            _ => shared.into_iter().rev().collect::<Vec<_>>().join("."),
        }
    }

    fn session_cookie(&self, token: &str) -> HeaderValue {
        set_cookie(SESSION, token, SESSION_TTL, Some(&self.cookie_domain()))
    }

    fn sign_in(&self, user: UserId) -> HeaderValue {
        let token = random_token();
        let now = Time::now();
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.retain(|_, (_, expires)| *expires > now);
        sessions.insert(token.clone(), (user, now.after(SESSION_TTL)));
        self.session_cookie(&token)
    }

    /// `next`, if it is a page of the dashboard or of a VM that exists.
    /// Anything else could send a person who just signed in to a stranger.
    fn safe_next(&self, next: &str) -> Option<String> {
        if next.starts_with('/') && !next.starts_with("//") && !next.contains('\\') {
            return Some(next.to_owned());
        }
        let url = url::Url::parse(next).ok().filter(|url| url.scheme() == "https")?;
        let host = url.host_str()?;
        let label = host.strip_suffix(&format!(".{}", self.config.instance_domain));
        let ours = host == self.config.base_domain
            || label.is_some_and(|name| self.store.vm_named(name).is_ok_and(|vm| vm.is_some()));
        ours.then(|| next.to_owned())
    }

    fn begin_login(&self, provider: &Provider, next: &str, silent: bool) -> Response {
        let (state, nonce) = (random_token(), random_token());
        let url = provider.login_url(&state, &nonce, silent);
        let login = format!("{state} {nonce} {silent} {next}");
        ([(header::SET_COOKIE, set_cookie(LOGIN, &login, LOGIN_TTL, None))], redirect(&url))
            .into_response()
    }

    fn sign_in_page(&self) -> Html<String> {
        let issuer = self.config.oidc.issuer.as_deref().unwrap_or_default();
        let host = url::Url::parse(issuer).ok().and_then(|url| url.host_str().map(str::to_owned));
        Html(pages::sign_in(&host.unwrap_or_default()))
    }

    async fn finish_login(&self, headers: &HeaderMap, answer: Callback) -> Result<UserId> {
        let provider = self.provider.get().ok_or_else(|| refuse(503, "sign-in is not ready"))?;
        if let Some(error) = answer.error {
            return Err(refuse(403, format!("login failed at the provider: {error}")));
        }
        let login = cookie(headers, LOGIN).unwrap_or_default();
        let mut parts = login.split(' ');
        let (state, nonce) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        if state.is_empty() || state != answer.state {
            return Err(refuse(400, "this login expired; start again at /login"));
        }
        let claims = provider.redeem(&answer.code, nonce).await.map_err(|error| {
            tracing::error!("login rejected: {error:#}");
            refuse(401, "the provider's answer could not be verified")
        })?;
        if let Some(user) = self.store.user_with_subject(&claims.sub)? {
            return Ok(user.id);
        }
        if !self.config.oidc.allow_signup {
            tracing::warn!(
                subject = claims.sub,
                email = claims.email,
                "login rejected: signups are closed"
            );
            return Err(refuse(403, "no Bento account for this login, and signups are closed"));
        }
        let range = self.config.private_range;
        let user =
            self.store.register_user(&claims.user_name(), &claims.email, &claims.sub, range)?;
        tracing::info!(user = %user.name, subnet = %user.subnet, "account created");
        Ok(user.id)
    }
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let pairs = headers.get_all(header::COOKIE).iter().filter_map(|value| value.to_str().ok());
    let value = pairs
        .flat_map(|pairs| pairs.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(name)?.strip_prefix('='))?;
    Some(percent_decode_str(value).decode_utf8_lossy().into_owned())
        .filter(|value| !value.is_empty())
}

/// Writes a cookie. An empty value deletes it.
fn set_cookie(name: &str, value: &str, ttl: Duration, domain: Option<&str>) -> HeaderValue {
    let value = utf8_percent_encode(value, NON_ALPHANUMERIC).to_string();
    let age = if value.is_empty() { 0 } else { ttl.as_secs() };
    let domain = domain.map(|domain| format!("; Domain={domain}")).unwrap_or_default();
    let text =
        format!("{name}={value}; Path=/{domain}; Max-Age={age}; HttpOnly; Secure; SameSite=Lax");
    HeaderValue::from_str(&text).expect("an encoded cookie is a valid header")
}

/// A 302. The target can hold text a client chose, so it is checked.
fn redirect(to: &str) -> Response {
    match HeaderValue::from_str(to) {
        Ok(to) => (StatusCode::FOUND, [(header::LOCATION, to)]).into_response(),
        Err(_) => Redirect::to("/").into_response(),
    }
}

type Shared = State<Arc<Auth>>;

pub fn router(auth: Arc<Auth>) -> Router {
    Router::new()
        .route("/login", get(login))
        .route("/callback", get(callback))
        .route("/logout", post(logout))
        .route("/link/{token}", get(show_link).post(use_link))
        .route("/access/{vm}", get(may_visit))
        .with_state(auth)
}

#[derive(Deserialize)]
struct LoginQuery {
    #[serde(default)]
    next: String,
}

async fn login(State(auth): Shared, Query(query): Query<LoginQuery>) -> Response {
    match auth.provider.get() {
        Some(provider) => {
            let next = auth.safe_next(&query.next).unwrap_or_else(|| "/".into());
            auth.begin_login(provider, &next, false)
        }
        None => (StatusCode::SERVICE_UNAVAILABLE, "sign-in is not ready, try again soon\n")
            .into_response(),
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Callback {
    code: String,
    state: String,
    error: Option<String>,
}

async fn callback(
    State(auth): Shared,
    headers: HeaderMap,
    Query(answer): Query<Callback>,
) -> Response {
    let login = cookie(&headers, LOGIN).unwrap_or_default();
    let mut parts = login.splitn(4, ' ').skip(2);
    let silent = parts.next() == Some("true");
    let next = parts.next().and_then(|next| auth.safe_next(next)).unwrap_or_else(|| "/".into());
    let probe_failed = silent && answer.error.is_some();
    let forget = set_cookie(LOGIN, "", LOGIN_TTL, None);

    let mut response = match auth.finish_login(&headers, answer).await {
        Ok(user) => {
            let mut response = redirect(&next);
            response.headers_mut().append(header::SET_COOKIE, auth.sign_in(user));
            response
        }
        Err(_) if probe_failed => {
            let mut response = auth.sign_in_page().into_response();
            let probed = set_cookie(PROBED, "1", LOGIN_TTL, None);
            response.headers_mut().append(header::SET_COOKIE, probed);
            response
        }
        Err(error) => {
            let refusal = error.downcast_ref::<Refusal>();
            if refusal.is_none() {
                tracing::error!("login failed: {error:#}");
            }
            let status = refusal.and_then(|refusal| StatusCode::from_u16(refusal.status).ok());
            let text = refusal.map_or("login failed", |refusal| &refusal.message);
            (status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), format!("{text}\n"))
                .into_response()
        }
    };
    response.headers_mut().append(header::SET_COOKIE, forget);
    response
}

async fn logout(State(auth): Shared, headers: HeaderMap) -> Response {
    if let Some(token) = cookie(&headers, SESSION) {
        auth.sessions.lock().unwrap_or_else(PoisonError::into_inner).remove(&token);
    }
    let mut response = redirect("/");
    // Without this mark the next page would sign the person in again.
    for cookie in [auth.session_cookie(""), set_cookie(PROBED, "1", LOGIN_TTL, None)] {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response
}

/// Lets a signed-in browser see the dashboard and offers everyone else the
/// sign-in page. A first visit tries a silent login, which signs a person in
/// who has a session at the provider.
pub async fn dashboard_gate(State(auth): Shared, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let is_file = request.uri().path().rsplit('/').next().is_some_and(|name| name.contains('.'));
    if is_file || auth.user(headers).is_ok() {
        return next.run(request).await;
    }
    let is_page = headers
        .get(header::ACCEPT)
        .is_some_and(|accept| accept.to_str().is_ok_and(|accept| accept.contains("text/html")));
    let tried = cookie(headers, LOGIN).or_else(|| cookie(headers, PROBED)).is_some();
    match auth.provider.get() {
        Some(provider) if is_page && !tried => auth.begin_login(provider, "/", true),
        _ => auth.sign_in_page().into_response(),
    }
}
async fn show_link(State(auth): Shared, headers: HeaderMap, Path(token): Path<String>) -> Response {
    let Ok(user) = auth.user(&headers) else {
        let next = utf8_percent_encode(&token, NON_ALPHANUMERIC);
        return redirect(&format!("/login?next=/link/{next}"));
    };
    let pairing = auth.store.pairing(&secret_hash(&token)).ok().flatten();
    match pairing
        .filter(|pairing| pairing.linked_user.is_none() && pairing.expires_at > Time::now())
    {
        Some(pairing) => Html(pages::confirm_link(&token, &pairing, &user)).into_response(),
        None => dead_link("This link has expired, was used already, or never existed."),
    }
}

async fn use_link(State(auth): Shared, headers: HeaderMap, Path(token): Path<String>) -> Response {
    let Ok(user) = auth.user(&headers) else {
        return (StatusCode::UNAUTHORIZED, "sign in and open the link again\n").into_response();
    };
    let Ok(Some(pairing)) = auth.store.pairing(&secret_hash(&token)) else {
        return dead_link("This link is not one Bento handed out.");
    };
    match auth.store.link(&pairing, user.id) {
        Ok(()) => {
            tracing::info!(user = %user.name, fingerprint = pairing.fingerprint, "SSH key linked");
            Html(pages::linked(&pairing, &user)).into_response()
        }
        Err(error) => dead_link(&error.to_string()),
    }
}

fn dead_link(reason: &str) -> Response {
    (StatusCode::GONE, Html(pages::dead_link(reason))).into_response()
}

/// Tells the proxy whether a visitor may open a VM's website.
async fn may_visit(State(auth): Shared, headers: HeaderMap, Path(vm): Path<String>) -> StatusCode {
    let Ok(user) = auth.user(&headers) else { return StatusCode::UNAUTHORIZED };
    let access = vm
        .parse::<VmId>()
        .and_then(|id| auth.store.vm(id))
        .and_then(|vm| auth.store.access(user.id, &vm));
    match access {
        Ok(Some(level)) if level >= Access::Visit => StatusCode::NO_CONTENT,
        _ => StatusCode::FORBIDDEN,
    }
}

/// Refuses a change that another website's page asked a browser for, and
/// forbids every page to be framed.
pub async fn guard(State(origin): State<Arc<str>>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let safe = matches!(*request.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    let own = match headers.get(header::ORIGIN) {
        Some(from) => from.as_bytes() == origin.as_bytes(),
        // A client that is not a browser sends no origin and no cookie.
        None => {
            let site = headers.get("sec-fetch-site").and_then(|site| site.to_str().ok());
            matches!(site, Some("same-origin" | "none")) || !headers.contains_key(header::COOKIE)
        }
    };
    let mut response = if safe || own {
        next.run(request).await
    } else {
        tracing::warn!(path = request.uri().path(), "refused a change from another site");
        let message = "a request that changes state must come from the dashboard";
        crate::api::Error(refuse(403, message)).into_response()
    };
    let headers = response.headers_mut();
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    let frame = HeaderValue::from_static("frame-ancestors 'none'");
    headers.entry(header::CONTENT_SECURITY_POLICY).or_insert(frame);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(base: &str, instance: &str) -> Arc<Auth> {
        let text = format!("base_domain = '{base}'\ninstance_domain = '{instance}'");
        let config = Arc::new(Config::parse(&text).unwrap());
        Auth::new(config, Arc::new(crate::store::tests::store()), "key")
    }

    fn headers(name: &'static str, value: &str) -> HeaderMap {
        HeaderMap::from_iter([(name.parse().unwrap(), value.parse().unwrap())])
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_session_covers_the_dashboard_and_the_websites() {
        assert_eq!(auth("bento.example.org", "example.org").cookie_domain(), "example.org");
        assert_eq!(auth("b.example.org", "vm.example.org").cookie_domain(), "example.org");
        assert_eq!(auth("bento.org", "example.org").cookie_domain(), "bento.org");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_returns_only_to_our_own_pages() {
        let auth = auth("bento.example.org", "example.org");
        for good in ["/", "/vm/x?y=1", "https://bento.example.org/new"] {
            assert_eq!(auth.safe_next(good).as_deref(), Some(good));
        }
        for bad in [
            "",
            "//evil.org",
            "/\\evil.org",
            "https://evil.org",
            "http://bento.example.org/",
            "https://no-such-vm.example.org/",
            "javascript:alert(1)",
        ] {
            assert_eq!(auth.safe_next(bad), None, "{bad}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_signs_in_and_a_wrong_internal_key_does_not() {
        let auth = auth("bento.example.org", "example.org");
        let range = auth.config.private_range;
        let user = auth.store.register_user("ada", "a@b", "sub", range).unwrap();
        let set = auth.sign_in(user.id);
        let pair = set.to_str().unwrap().split(';').next().unwrap().to_owned();
        assert_eq!(auth.user(&headers("cookie", &format!("a=b; {pair}"))).unwrap().name, "ada");
        assert!(auth.user(&headers("cookie", "bento_session=x")).is_err());

        let mut internal = headers(INTERNAL_KEY, "key");
        internal.insert(INTERNAL_USER, user.id.to_string().parse().unwrap());
        assert_eq!(auth.user(&internal).unwrap().name, "ada");
        internal.insert(INTERNAL_KEY, "guess".parse().unwrap());
        assert!(auth.user(&internal).is_err());
    }
}
