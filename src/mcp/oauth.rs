//! The OAuth 2.1 server of the MCP connector.
//!
//! An app registers itself, sends the user's browser here, and the user says
//! yes on a dashboard page. The app then trades a code for an access token of
//! an hour and a refresh token of 90 days. Apps are public clients: they have
//! no secret, and PKCE ties a code to the app that asked for it.
//!
//! Every credential of one approval has the same *family*. Codes and refresh
//! tokens work once. One that comes back a second time was stolen or replayed,
//! so its whole family ends.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use super::Shared;
use crate::error::{Result, refuse};
use crate::store::{OauthRecord, Store};
use crate::types::{Time, UserId, random_token, secret_hash};

pub const SCOPE: &str = "bento";
const CODE_TTL: Duration = Duration::from_secs(60);
const ACCESS_TTL: Duration = Duration::from_secs(60 * 60);
const REFRESH_TTL: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// An app nobody approved is forgotten after this.
const UNUSED_CLIENT_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const CONSENT_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_CONSENTS: usize = 1024;

/// An app, as version 0.9 also stores it.
#[derive(Debug, Serialize, Deserialize)]
pub struct App {
    pub name: Option<String>,
    pub redirect_uris: Vec<String>,
}

impl App {
    pub fn load(store: &Store, id: &str) -> Result<Option<Self>> {
        let record = store.oauth("client", id)?;
        Ok(record.map(|record| serde_json::from_str(&record.body)).transpose()?)
    }

    fn save(&self, store: &Store, id: &str, ttl: Option<Duration>) -> Result<()> {
        let record = OauthRecord {
            key: id.to_owned(),
            body: serde_json::to_string(self)?,
            client: Some(id.to_owned()),
            expires_at: ttl.map(|ttl| Time::now().after(ttl)),
            ..OauthRecord::default()
        };
        store.put_oauth("client", &record)
    }
}

/// An app waiting for the user's answer.
#[derive(Clone)]
pub struct Consent {
    pub user: UserId,
    pub client: String,
    pub redirect_uri: String,
    state: Option<String>,
    challenge: String,
    asked: Instant,
}

#[derive(Default)]
pub struct Consents(Mutex<HashMap<String, Consent>>);

impl Consents {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Consent>> {
        let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        waiting.retain(|_, consent| consent.asked.elapsed() < CONSENT_TTL);
        waiting
    }

    fn add(&self, consent: Consent) -> Result<String> {
        let mut waiting = self.lock();
        if waiting.len() >= MAX_CONSENTS {
            return Err(refuse(503, "too many apps are waiting for an answer"));
        }
        let id = random_token();
        waiting.insert(id.clone(), consent);
        Ok(id)
    }

    pub fn get(&self, id: &str, user: UserId) -> Option<Consent> {
        self.lock().get(id).filter(|consent| consent.user == user).cloned()
    }

    fn take(&self, id: &str, user: UserId) -> Option<Consent> {
        let mut waiting = self.lock();
        if waiting.get(id)?.user != user {
            return None;
        }
        waiting.remove(id)
    }
}

/// Where an app may receive a code: a site with TLS, or the user's own
/// machine.
fn redirect_allowed(uri: &str) -> bool {
    let Ok(url) = Url::parse(uri) else { return false };
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let plain = url.username().is_empty() && url.password().is_none() && url.fragment().is_none();
    plain && (url.scheme() == "https" || url.scheme() == "http" && local)
}

/// A program on the user's machine listens on a new port each time.
fn redirect_matches(registered: &str, asked: &str) -> bool {
    let (Ok(mut known), Ok(asked_url)) = (Url::parse(registered), Url::parse(asked)) else {
        return false;
    };
    if known.scheme() == "http" {
        let _ = known.set_port(asked_url.port());
        return known == asked_url;
    }
    registered == asked
}

// ------------------------------------------------------------ endpoints

pub async fn metadata(State(mcp): Shared) -> Json<Value> {
    let origin = &mcp.origin;
    Json(json!({
        "issuer": origin,
        "authorization_endpoint": format!("{origin}/oauth/authorize"),
        "token_endpoint": format!("{origin}/oauth/token"),
        "registration_endpoint": format!("{origin}/oauth/register"),
        "revocation_endpoint": format!("{origin}/oauth/revoke"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"],
        "revocation_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
        "scopes_supported": [SCOPE],
        "authorization_response_iss_parameter_supported": true,
    }))
}

pub async fn resource_metadata(State(mcp): Shared) -> Json<Value> {
    Json(json!({
        "resource": mcp.url(),
        "authorization_servers": [mcp.origin],
        "scopes_supported": [SCOPE],
        "bearer_methods_supported": ["header"],
        "resource_name": "Bento",
    }))
}

/// An OAuth error, in the shape apps expect.
fn failure(status: StatusCode, code: &str, description: &str) -> Response {
    let body = json!({ "error": code, "error_description": description });
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

fn server_error(error: &anyhow::Error) -> Response {
    tracing::error!("OAuth: {error:#}");
    failure(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "the request failed")
}

#[derive(Deserialize)]
pub struct Register {
    client_name: Option<String>,
    #[serde(default)]
    redirect_uris: Vec<String>,
}

pub async fn register(State(mcp): Shared, Json(request): Json<Register>) -> Response {
    let uris = request.redirect_uris;
    if uris.is_empty() || uris.len() > 16 || !uris.iter().all(|uri| redirect_allowed(uri)) {
        let message = "redirect_uris must be https, or http on localhost";
        return failure(StatusCode::BAD_REQUEST, "invalid_redirect_uri", message);
    }
    let id = random_token();
    let app = App { name: request.client_name, redirect_uris: uris };
    if let Err(error) = app.save(&mcp.app.store, &id, Some(UNUSED_CLIENT_TTL)) {
        return server_error(&error);
    }
    let answer = json!({
        "client_id": id,
        "client_name": app.name,
        "redirect_uris": app.redirect_uris,
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        "scope": SCOPE,
    });
    (StatusCode::CREATED, [(header::CACHE_CONTROL, "no-store")], Json(answer)).into_response()
}

#[derive(Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct Authorize {
    response_type: String,
    client_id: String,
    redirect_uri: String,
    state: Option<String>,
    code_challenge: String,
    code_challenge_method: String,
}

pub async fn authorize(
    State(mcp): Shared,
    headers: HeaderMap,
    uri: Uri,
    Query(request): Query<Authorize>,
) -> Response {
    let app = match App::load(&mcp.app.store, &request.client_id) {
        Ok(app) => app,
        Err(error) => return server_error(&error),
    };
    // Until the client and its address are known to match, an error stays
    // here: the address could be anyone's.
    let known = app.is_some_and(|app| {
        app.redirect_uris.iter().any(|known| redirect_matches(known, &request.redirect_uri))
    });
    if !known {
        let message = "this app is not registered here, or asks for an address it did not register";
        return failure(StatusCode::BAD_REQUEST, "invalid_request", message);
    }
    let Ok(user) = mcp.app.auth.user(&headers) else {
        let next = percent_encoding::utf8_percent_encode(
            uri.path_and_query().map_or("/", |path| path.as_str()),
            percent_encoding::NON_ALPHANUMERIC,
        );
        return Redirect::to(&format!("/login?next={next}")).into_response();
    };
    let consent = Consent {
        user: user.id,
        client: request.client_id,
        redirect_uri: request.redirect_uri,
        state: request.state,
        challenge: request.code_challenge,
        asked: Instant::now(),
    };
    if request.response_type != "code" {
        return Redirect::to(&answer_url(&mcp.origin, &consent, Err("unsupported_response_type")))
            .into_response();
    }
    if request.code_challenge_method != "S256" || consent.challenge.len() != 43 {
        return Redirect::to(&answer_url(&mcp.origin, &consent, Err("invalid_request")))
            .into_response();
    }
    match mcp.consents.add(consent) {
        Ok(id) => Redirect::to(&format!("/authorize-app?request={id}")).into_response(),
        Err(error) => {
            failure(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable", &error.to_string())
        }
    }
}

/// The app's address with a code or an error.
fn answer_url(origin: &str, consent: &Consent, answer: Result<&str, &str>) -> String {
    let Ok(mut url) = Url::parse(&consent.redirect_uri) else { return "/".to_owned() };
    {
        let mut query = url.query_pairs_mut();
        match answer {
            Ok(code) => query.append_pair("code", code),
            Err(error) => query.append_pair("error", error),
        };
        if let Some(state) = &consent.state {
            query.append_pair("state", state);
        }
        query.append_pair("iss", origin);
    }
    url.into()
}

/// The user answered. Returns where the browser goes next.
pub fn answer(
    store: &Store,
    consents: &Consents,
    origin: &str,
    id: &str,
    user: UserId,
    approve: bool,
) -> Result<Option<String>> {
    let Some(consent) = consents.take(id, user) else { return Ok(None) };
    if !approve {
        return Ok(Some(answer_url(origin, &consent, Err("access_denied"))));
    }
    let code = random_token();
    let body = json!({ "redirect_uri": consent.redirect_uri, "challenge": consent.challenge });
    let record = Grant { client: consent.client.clone(), user, family: random_token() };
    store.put_oauth("code", &record.record(&code, body, CODE_TTL))?;
    Ok(Some(answer_url(origin, &consent, Ok(&code))))
}

/// What every credential says: which app acts for whom, by which approval.
struct Grant {
    client: String,
    user: UserId,
    family: String,
}

impl Grant {
    fn of(record: OauthRecord) -> Option<Self> {
        let user = UserId(record.subject?.parse().ok()?);
        Some(Self { client: record.client?, user, family: record.family? })
    }

    fn record(&self, secret: &str, body: Value, ttl: Duration) -> OauthRecord {
        OauthRecord {
            key: secret_hash(secret),
            body: body.to_string(),
            client: Some(self.client.clone()),
            family: Some(self.family.clone()),
            subject: Some(self.user.to_string()),
            expires_at: Some(Time::now().after(ttl)),
        }
    }
}

#[derive(Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct TokenRequest {
    grant_type: String,
    client_id: String,
    code: String,
    code_verifier: String,
    redirect_uri: String,
    refresh_token: String,
}

pub async fn token(State(mcp): Shared, Form(request): Form<TokenRequest>) -> Response {
    match redeem(&mcp.app.store, &request) {
        Ok(Ok(tokens)) => ([(header::CACHE_CONTROL, "no-store")], Json(tokens)).into_response(),
        Ok(Err(code)) => failure(StatusCode::BAD_REQUEST, code, "the credential is not valid"),
        Err(error) => server_error(&error),
    }
}

/// Trades a code or a refresh token for new tokens. The inner error is an
/// OAuth error code.
fn redeem(store: &Store, request: &TokenRequest) -> Result<Result<Value, &'static str>> {
    let (kind, used, secret) = match &*request.grant_type {
        "authorization_code" => ("code", "used-code", &request.code),
        "refresh_token" => ("refresh", "used-refresh", &request.refresh_token),
        _ => return Ok(Err("unsupported_grant_type")),
    };
    let key = secret_hash(secret);
    let Some(record) = store.take_oauth(kind, &key)? else {
        if let Some(family) = store.oauth(used, &key)?.and_then(|record| record.family) {
            tracing::warn!("a used OAuth {kind} came back; its approval is revoked");
            store.revoke_family(&family)?;
        }
        return Ok(Err("invalid_grant"));
    };
    let body: Value = serde_json::from_str(&record.body)?;
    // A record of version 0.9 can lack a family.
    let record = OauthRecord { family: record.family.or_else(|| Some(random_token())), ..record };
    let Some(grant) = Grant::of(record) else { return Ok(Err("invalid_grant")) };
    let mark = if kind == "code" { ACCESS_TTL } else { REFRESH_TTL };
    store.put_oauth(used, &grant.record(secret, Value::Null, mark))?;
    if grant.client != request.client_id {
        return Ok(Err("invalid_grant"));
    }
    if kind == "code" {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&request.code_verifier));
        if body["challenge"] != *challenge || body["redirect_uri"] != *request.redirect_uri {
            return Ok(Err("invalid_grant"));
        }
        // Someone approved this app, so it stays.
        if let Some(app) = App::load(store, &grant.client)? {
            app.save(store, &grant.client, None)?;
        }
    }
    // When the approval happened, for the list of connected apps.
    let now = Time::now().0.unix_timestamp();
    let since = body["grant_established_at"]["secs_since_epoch"].as_i64().unwrap_or(now);
    let since = json!({ "grant_established_at": { "secs_since_epoch": since } });
    let (access, refresh) = (random_token(), random_token());
    store.put_oauth("token", &grant.record(&access, since.clone(), ACCESS_TTL))?;
    store.put_oauth("refresh", &grant.record(&refresh, since, REFRESH_TTL))?;
    Ok(Ok(json!({
        "access_token": access,
        "token_type": "Bearer",
        "expires_in": ACCESS_TTL.as_secs(),
        "refresh_token": refresh,
        "scope": SCOPE,
    })))
}

#[derive(Deserialize)]
pub struct Revoke {
    token: String,
}

/// Ends the approval a token came from. The answer is the same for a token
/// that does not exist.
pub async fn revoke(State(mcp): Shared, Form(request): Form<Revoke>) -> Response {
    let store = &mcp.app.store;
    let key = secret_hash(&request.token);
    let revoked = ["token", "refresh"].iter().try_for_each(|kind| -> Result<()> {
        if let Some(family) = store.oauth(kind, &key)?.and_then(|record| record.family) {
            store.revoke_family(&family)?;
        }
        Ok(())
    });
    revoked.map_or_else(|error| server_error(&error), |()| StatusCode::OK.into_response())
}

/// Who an access token acts for, and through which app.
pub fn authenticate(store: &Store, token: &str) -> Result<Option<(UserId, String)>> {
    let record = store.oauth("token", &secret_hash(token))?;
    Ok(record.and_then(|record| Some((UserId(record.subject?.parse().ok()?), record.client?))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERIFIER: &str = "a-verifier-that-is-at-least-forty-three-characters-long";

    fn code(store: &Store) -> String {
        let app = App { name: None, redirect_uris: vec!["https://app.example/cb".into()] };
        app.save(store, "app", None).unwrap();
        let consents = Consents::default();
        let id = consents
            .add(Consent {
                user: UserId(7),
                client: "app".into(),
                redirect_uri: "https://app.example/cb".into(),
                state: Some("s".into()),
                challenge: URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER)),
                asked: Instant::now(),
            })
            .unwrap();
        assert!(
            answer(store, &consents, "https://b.example", &id, UserId(8), true).unwrap().is_none()
        );
        let url =
            answer(store, &consents, "https://b.example", &id, UserId(7), true).unwrap().unwrap();
        let url = Url::parse(&url).unwrap();
        let get = |name| url.query_pairs().find(|(key, _)| key == name).unwrap().1.into_owned();
        assert_eq!((get("state"), get("iss")), ("s".into(), "https://b.example".into()));
        get("code")
    }

    fn by_code(code: &str, verifier: &str) -> TokenRequest {
        TokenRequest {
            grant_type: "authorization_code".into(),
            client_id: "app".into(),
            code: code.into(),
            code_verifier: verifier.into(),
            redirect_uri: "https://app.example/cb".into(),
            ..TokenRequest::default()
        }
    }

    fn by_refresh(token: &Value) -> TokenRequest {
        TokenRequest {
            grant_type: "refresh_token".into(),
            client_id: "app".into(),
            refresh_token: token.as_str().unwrap().into(),
            ..TokenRequest::default()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_code_becomes_tokens_that_refresh() {
        let store = crate::store::tests::store();
        let first = redeem(&store, &by_code(&code(&store), VERIFIER)).unwrap().unwrap();
        let access = first["access_token"].as_str().unwrap();
        assert_eq!(authenticate(&store, access).unwrap(), Some((UserId(7), "app".into())));
        let second = redeem(&store, &by_refresh(&first["refresh_token"])).unwrap().unwrap();
        assert!(authenticate(&store, second["access_token"].as_str().unwrap()).unwrap().is_some());
        // The first refresh token is stolen, or a thief used it first.
        assert_eq!(
            redeem(&store, &by_refresh(&first["refresh_token"])).unwrap(),
            Err("invalid_grant")
        );
        assert!(authenticate(&store, second["access_token"].as_str().unwrap()).unwrap().is_none());
        assert_eq!(
            redeem(&store, &by_refresh(&second["refresh_token"])).unwrap(),
            Err("invalid_grant")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_code_works_once_and_only_with_its_verifier() {
        let store = crate::store::tests::store();
        let wrong = code(&store);
        assert_eq!(redeem(&store, &by_code(&wrong, "guess")).unwrap(), Err("invalid_grant"));
        assert_eq!(redeem(&store, &by_code(&wrong, VERIFIER)).unwrap(), Err("invalid_grant"));
        let replayed = code(&store);
        let tokens = redeem(&store, &by_code(&replayed, VERIFIER)).unwrap().unwrap();
        assert_eq!(redeem(&store, &by_code(&replayed, VERIFIER)).unwrap(), Err("invalid_grant"));
        assert!(authenticate(&store, tokens["access_token"].as_str().unwrap()).unwrap().is_none());
    }

    #[test]
    fn codes_go_only_to_safe_registered_addresses() {
        for good in ["https://claude.ai/cb", "http://localhost:99/cb", "http://127.0.0.1/cb"] {
            assert!(redirect_allowed(good), "{good}");
        }
        for bad in [
            "http://evil.example/cb",
            "javascript:alert(1)",
            "https://a@b.example/",
            "https://a.example/#x",
        ] {
            assert!(!redirect_allowed(bad), "{bad}");
        }
        assert!(redirect_matches("http://localhost/cb", "http://localhost:4567/cb"));
        assert!(!redirect_matches("http://localhost/cb", "http://localhost:4567/other"));
        assert!(!redirect_matches("https://a.example/cb", "https://a.example:444/cb"));
    }
}
