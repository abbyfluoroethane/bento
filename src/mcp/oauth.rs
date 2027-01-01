//! The OAuth 2.1 server of the MCP connector (public clients with PKCE and
//! single-use rotating credentials grouped by family).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Redirect, Response};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use super::Shared;
use crate::error::{Result, refuse};
use crate::store::{OauthRecord, OauthTx, Store};
use crate::types::{Time, UserId, lock_unpoison, random_token, secret_hash};

pub const SCOPE: &str = "bento";
const CODE_TTL: Duration = Duration::from_secs(60);
const ACCESS_TTL: Duration = Duration::from_secs(60 * 60);
const REFRESH_TTL: Duration = Duration::from_secs(90 * 24 * 60 * 60);
const UNUSED_CLIENT_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const CONSENT_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_CONSENTS: usize = 1024;
const MAX_CLIENT_NAME: usize = 256;
const MAX_REDIRECT_URIS: usize = 16;
const MAX_REDIRECT_URI: usize = 2048;

#[derive(Debug, Serialize, Deserialize)]
pub struct App {
    pub name: Option<String>,
    pub redirect_uris: Vec<String>,
}

impl App {
    fn decode(rec: Option<OauthRecord>) -> Result<Option<Self>> {
        Ok(rec.map(|r| serde_json::from_str(&r.body)).transpose()?)
    }
    fn encode(&self, id: &str, ttl: Option<Duration>) -> Result<OauthRecord> {
        Ok(OauthRecord {
            key: id.to_owned(),
            body: serde_json::to_string(self)?,
            client: Some(id.to_owned()),
            expires_at: ttl.map(|t| Time::now().after(t)),
            ..OauthRecord::default()
        })
    }
    pub fn load(store: &Store, id: &str) -> Result<Option<Self>> {
        Self::decode(store.oauth("client", id)?)
    }
    fn save(&self, store: &Store, id: &str, ttl: Option<Duration>) -> Result<()> {
        store.put_oauth("client", &self.encode(id, ttl)?)
    }
}

#[derive(Serialize, Deserialize)]
struct CodeBody {
    redirect_uri: String,
    challenge: String,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct EstablishedAt {
    secs_since_epoch: i64,
}

#[derive(Default, Serialize, Deserialize)]
struct GrantBody {
    grant_established_at: Option<EstablishedAt>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct TokenResponse {
    access_token: String,
    token_type: &'static str,
    expires_in: u64,
    refresh_token: String,
    scope: &'static str,
}

pub fn established_at(body: &str) -> Result<i64> {
    Ok(serde_json::from_str::<GrantBody>(body)?
        .grant_established_at
        .map_or(0, |a| a.secs_since_epoch))
}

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
        let mut waiting = lock_unpoison(&self.0);
        waiting.retain(|_, c| c.asked.elapsed() < CONSENT_TTL);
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
        self.lock().get(id).filter(|c| c.user == user).cloned()
    }
    fn take(&self, id: &str, user: UserId) -> Option<Consent> {
        let mut waiting = self.lock();
        (waiting.get(id)?.user == user).then(|| waiting.remove(id)).flatten()
    }
}

fn redirect_allowed(uri: &str) -> bool {
    let Ok(url) = Url::parse(uri) else { return false };
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let plain = url.username().is_empty() && url.password().is_none() && url.fragment().is_none();
    plain && (url.scheme() == "https" || (url.scheme() == "http" && local))
}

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

fn json_no_store(status: StatusCode, body: impl Serialize) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

fn failure(status: StatusCode, code: &str, description: &str) -> Response {
    json_no_store(status, json!({ "error": code, "error_description": description }))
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

pub async fn register(State(mcp): Shared, Json(req): Json<Register>) -> Response {
    let uris = req.redirect_uris;
    if req.client_name.as_deref().is_some_and(|n| n.len() > MAX_CLIENT_NAME)
        || uris.len() > MAX_REDIRECT_URIS
        || uris.iter().any(|u| u.len() > MAX_REDIRECT_URI)
    {
        return failure(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "client_name or redirect_uris exceed allowed limits",
        );
    }
    if uris.is_empty() || !uris.iter().all(|u| redirect_allowed(u)) {
        return failure(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uris must be https, or http on localhost",
        );
    }
    let (id, app) = (random_token(), App { name: req.client_name, redirect_uris: uris });
    if let Err(err) = app.save(&mcp.app.store, &id, Some(UNUSED_CLIENT_TTL)) {
        return server_error(&err);
    }
    json_no_store(
        StatusCode::CREATED,
        json!({
            "client_id": id, "client_name": app.name, "redirect_uris": app.redirect_uris,
            "grant_types": ["authorization_code", "refresh_token"], "response_types": ["code"],
            "token_endpoint_auth_method": "none", "scope": SCOPE,
        }),
    )
}

#[derive(Default, Deserialize)]
#[serde(default)]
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
    Query(req): Query<Authorize>,
) -> Response {
    let app = match App::load(&mcp.app.store, &req.client_id) {
        Ok(app) => app,
        Err(err) => return server_error(&err),
    };
    if !app.is_some_and(|a| a.redirect_uris.iter().any(|k| redirect_matches(k, &req.redirect_uri)))
    {
        return failure(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "this app is not registered here, or asks for an address it did not register",
        );
    }
    let Ok(user) = mcp.app.auth.user(&headers) else {
        let next = percent_encoding::utf8_percent_encode(
            uri.path_and_query().map_or("/", |p| p.as_str()),
            percent_encoding::NON_ALPHANUMERIC,
        );
        return Redirect::to(&format!("/login?next={next}")).into_response();
    };
    let consent = Consent {
        user: user.id,
        client: req.client_id,
        redirect_uri: req.redirect_uri,
        state: req.state,
        challenge: req.code_challenge,
        asked: Instant::now(),
    };
    if req.response_type != "code" {
        return Redirect::to(&answer_url(&mcp.origin, &consent, Err("unsupported_response_type")))
            .into_response();
    }
    if req.code_challenge_method != "S256" || consent.challenge.len() != 43 {
        return Redirect::to(&answer_url(&mcp.origin, &consent, Err("invalid_request")))
            .into_response();
    }
    match mcp.consents.add(consent) {
        Ok(id) => Redirect::to(&format!("/authorize-app?request={id}")).into_response(),
        Err(err) => {
            failure(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable", &err.to_string())
        }
    }
}

fn answer_url(origin: &str, consent: &Consent, answer: Result<&str, &str>) -> String {
    let Ok(mut url) = Url::parse(&consent.redirect_uri) else { return "/".to_owned() };
    {
        let mut q = url.query_pairs_mut();
        match answer {
            Ok(c) => q.append_pair("code", c),
            Err(e) => q.append_pair("error", e),
        };
        if let Some(state) = &consent.state {
            q.append_pair("state", state);
        }
        q.append_pair("iss", origin);
    }
    url.into()
}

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
    let body = serde_json::to_string(&CodeBody {
        redirect_uri: consent.redirect_uri.clone(),
        challenge: consent.challenge.clone(),
    })?;
    let grant = Grant { client: consent.client.clone(), user, family: random_token() };
    store.put_oauth("code", &grant.record(&code, body, CODE_TTL))?;
    Ok(Some(answer_url(origin, &consent, Ok(&code))))
}

struct Grant {
    client: String,
    user: UserId,
    family: String,
}

impl Grant {
    fn of(rec: OauthRecord) -> Option<Self> {
        Some(Self {
            client: rec.client?,
            user: UserId(rec.subject?.parse().ok()?),
            family: rec.family?,
        })
    }
    fn record(&self, secret: &str, body: String, ttl: Duration) -> OauthRecord {
        OauthRecord {
            key: secret_hash(secret),
            body,
            client: Some(self.client.clone()),
            family: Some(self.family.clone()),
            subject: Some(self.user.to_string()),
            expires_at: Some(Time::now().after(ttl)),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct TokenRequest {
    grant_type: String,
    client_id: String,
    code: String,
    code_verifier: String,
    redirect_uri: String,
    refresh_token: String,
}

pub async fn token(State(mcp): Shared, Form(req): Form<TokenRequest>) -> Response {
    match redeem(&mcp.app.store, &req) {
        Ok(Ok(tokens)) => json_no_store(StatusCode::OK, tokens),
        Ok(Err(code)) => failure(StatusCode::BAD_REQUEST, code, "the credential is not valid"),
        Err(err) => server_error(&err),
    }
}

fn redeem(store: &Store, req: &TokenRequest) -> Result<Result<TokenResponse, &'static str>> {
    let (kind, used, secret) = match &*req.grant_type {
        "authorization_code" => ("code", "used-code", &req.code),
        "refresh_token" => ("refresh", "used-refresh", &req.refresh_token),
        _ => return Ok(Err("unsupported_grant_type")),
    };
    let key = secret_hash(secret);
    store.tx_oauth(|tx: &OauthTx<'_>| {
        let Some(rec) = tx.take_oauth(kind, &key)? else {
            if let Some(family) = tx.oauth(used, &key)?.and_then(|r| r.family) {
                tracing::warn!("a used OAuth {kind} came back; its approval is revoked");
                tx.revoke_family(&family)?;
            }
            return Ok(Err("invalid_grant"));
        };
        let body_text = rec.body;
        let rec = OauthRecord {
            body: String::new(),
            family: rec.family.or_else(|| Some(random_token())),
            ..rec
        };
        let Some(grant) = Grant::of(rec) else { return Ok(Err("invalid_grant")) };
        let mark = if kind == "code" { ACCESS_TTL } else { REFRESH_TTL };
        tx.put_oauth(used, &grant.record(secret, "null".to_owned(), mark))?;
        if grant.client != req.client_id {
            return Ok(Err("invalid_grant"));
        }
        let now = Time::now().0.unix_timestamp();
        let since = if kind == "code" {
            let cb: CodeBody = serde_json::from_str(&body_text)?;
            let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&req.code_verifier));
            if cb.challenge != challenge || cb.redirect_uri != req.redirect_uri {
                return Ok(Err("invalid_grant"));
            }
            if let Some(app) = App::decode(tx.oauth("client", &grant.client)?)? {
                tx.put_oauth("client", &app.encode(&grant.client, None)?)?;
            }
            now
        } else {
            serde_json::from_str::<GrantBody>(&body_text)?
                .grant_established_at
                .map_or(now, |a| a.secs_since_epoch)
        };
        let meta = serde_json::to_string(&GrantBody {
            grant_established_at: Some(EstablishedAt { secs_since_epoch: since }),
        })?;
        let (access, refresh) = (random_token(), random_token());
        tx.put_oauth("token", &grant.record(&access, meta.clone(), ACCESS_TTL))?;
        tx.put_oauth("refresh", &grant.record(&refresh, meta, REFRESH_TTL))?;
        Ok(Ok(TokenResponse {
            access_token: access,
            token_type: "Bearer",
            expires_in: ACCESS_TTL.as_secs(),
            refresh_token: refresh,
            scope: SCOPE,
        }))
    })
}

#[derive(Deserialize)]
pub struct Revoke {
    token: String,
}

pub async fn revoke(State(mcp): Shared, Form(req): Form<Revoke>) -> Response {
    let key = secret_hash(&req.token);
    let revoked = mcp.app.store.tx_oauth(|tx| {
        for kind in ["token", "refresh"] {
            if let Some(family) = tx.oauth(kind, &key)?.and_then(|r| r.family) {
                tx.revoke_family(&family)?;
            }
        }
        Ok(())
    });
    revoked.map_or_else(|e| server_error(&e), |()| StatusCode::OK.into_response())
}

pub fn authenticate(store: &Store, token: &str) -> Result<Option<(UserId, String)>> {
    Ok(store
        .oauth("token", &secret_hash(token))?
        .and_then(|r| Some((UserId(r.subject?.parse().ok()?), r.client?))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERIFIER: &str = "a-verifier-that-is-at-least-forty-three-characters-long";

    fn code(store: &Store) -> String {
        App { name: None, redirect_uris: vec!["https://app.example/cb".into()] }
            .save(store, "app", None)
            .unwrap();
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
        let url = Url::parse(
            &answer(store, &consents, "https://b.example", &id, UserId(7), true).unwrap().unwrap(),
        )
        .unwrap();
        let get = |k| url.query_pairs().find(|(key, _)| key == k).unwrap().1.into_owned();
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

    fn by_refresh(token: &str) -> TokenRequest {
        TokenRequest {
            grant_type: "refresh_token".into(),
            client_id: "app".into(),
            refresh_token: token.into(),
            ..TokenRequest::default()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_code_becomes_tokens_that_refresh() {
        let store = crate::store::tests::store();
        let first = redeem(&store, &by_code(&code(&store), VERIFIER)).unwrap().unwrap();
        assert_eq!(
            authenticate(&store, &first.access_token).unwrap(),
            Some((UserId(7), "app".into()))
        );
        let second = redeem(&store, &by_refresh(&first.refresh_token)).unwrap().unwrap();
        assert!(authenticate(&store, &second.access_token).unwrap().is_some());
        assert_eq!(
            redeem(&store, &by_refresh(&first.refresh_token)).unwrap(),
            Err("invalid_grant")
        );
        assert!(authenticate(&store, &second.access_token).unwrap().is_none());
        assert_eq!(
            redeem(&store, &by_refresh(&second.refresh_token)).unwrap(),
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
        assert!(authenticate(&store, &tokens.access_token).unwrap().is_none());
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
