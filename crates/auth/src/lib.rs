//! OIDC login for the dashboard, base-domain session cookies,
//! per-request authorization against owner and shares, and API tokens
//! (SPEC 9.2, 13).
//!
//! The session cookie identifies the user and nothing else. Authorization
//! runs per request against owner and shares keyed by instance UUID, so a
//! cookie grants nothing on a name that changed hands.

use std::error::Error as StdError;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use base64::Engine;
use bento_types::{Token, User};
use http::header::{CONTENT_TYPE, COOKIE, HeaderValue, LOCATION, SET_COOKIE};
use http::{HeaderMap, Response, StatusCode};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use time::{Duration, OffsetDateTime};

mod authorize;
mod landing;
mod middleware;
mod oidc;
mod page;
pub use page::sign_in_page;
mod pairing;
mod session;
mod token;

pub use landing::is_dashboard_asset;
pub use middleware::{UserId, user_id_from_parts};
pub use oidc::{
    Claims, Exchanger, NewAccount, ProviderClient, ProviderError, Provisioner, Verifier,
};
pub use pairing::{LINK_PATH_PREFIX, LinkOutcome, PairingStore, new_link_token};
pub use session::{MemorySessionStore, SESSION_COOKIE_NAME, Session, SessionStore};
pub use token::{TOKEN_PREFIX, TokenLookup, bearer_token, hash_token};

/// The body type used by framework-neutral authentication responses.
pub type HttpResponse = Response<String>;

/// An error returned by a consumer-side store implementation.
pub type BoxError = Box<dyn StdError + Send + Sync + 'static>;

/// Errors returned by authentication and authorization.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No valid session or token was presented.
    #[error("unauthenticated")]
    Unauthenticated,
    /// The caller is authenticated but neither owns the instance nor
    /// holds a share on its UUID.
    #[error("forbidden")]
    Forbidden,
    /// The presented API token exists but its expiry time has passed.
    #[error("token expired")]
    TokenExpired,
    /// The OIDC login succeeded but no users row has the presented
    /// subject and no provisioner is configured, so signups are closed
    /// (SPEC 13).
    #[error("no account for OIDC subject")]
    NoAccount,
    #[error("storing an API token failed")]
    StoreToken(#[source] BoxError),
    #[error("looking up an API token failed")]
    LookupToken(#[source] BoxError),
    #[error("deleting an API token failed")]
    DeleteToken(#[source] BoxError),
    #[error("storing a session failed")]
    StoreSession(#[source] BoxError),
    #[error("access check for instance {instance_uuid} failed")]
    CheckAccess {
        instance_uuid: String,
        #[source]
        source: BoxError,
    },
}

/// Results returned by this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Resolves an OIDC subject to a Bento user (`users.oidc_subject`).
#[async_trait]
pub trait UserStore: Send + Sync {
    /// Returns the user whose `oidc_subject` column matches `subject`, or
    /// `None` when no such user exists.
    async fn user_by_oidc_subject(
        &self,
        subject: &str,
    ) -> std::result::Result<Option<User>, BoxError>;

    /// Returns the user with the given primary key.
    async fn user_by_id(&self, id: i64) -> std::result::Result<Option<User>, BoxError>;
}

/// Answers the per-request authorization question of SPEC 13.
#[async_trait]
pub trait AccessStore: Send + Sync {
    /// Reports whether the user owns the instance with the given UUID or
    /// holds a shares row keyed on that UUID. It must key on the UUID,
    /// never on the name (SPEC 12).
    async fn has_access(
        &self,
        instance_uuid: &str,
        user_id: i64,
    ) -> std::result::Result<bool, BoxError>;
}

/// Persists API tokens. Only the hash of a token is stored (SPEC 13).
#[async_trait]
pub trait TokenStore: Send + Sync {
    /// Inserts a token row. `None` means the token does not expire.
    async fn create_token(
        &self,
        user_id: i64,
        hash: &str,
        expires_at: Option<OffsetDateTime>,
    ) -> std::result::Result<Token, BoxError>;

    /// Returns the lookup outcome for `hash`. The row comes back whatever
    /// its expiry, because this crate enforces expiry against its own clock.
    async fn token_by_hash(&self, hash: &str) -> std::result::Result<TokenLookup, BoxError>;

    /// Removes a token row.
    async fn delete_token(&self, id: i64) -> std::result::Result<(), BoxError>;
}

/// Whether a name belongs to an instance. The post-login redirect checks
/// this because the instance domain can hold names that point at another
/// host (SPEC 13).
#[async_trait]
pub trait InstanceNames: Send + Sync {
    /// Whether an instance of this name exists. An error reads as "no".
    async fn exists(&self, name: &str) -> bool;
}

type Clock = Arc<dyn Fn() -> OffsetDateTime + Send + Sync>;

/// Ties sessions, OIDC login, authorization, and API tokens together.
pub struct Service {
    base_domain: String,
    /// The domain instances publish under (SPEC 7.1). Equal to
    /// `base_domain` unless the operator splits them.
    instance_domain: String,
    /// Resolves a label to an instance for the redirect check. `None`
    /// refuses every host but the base domain.
    instance_names: Option<Arc<dyn InstanceNames>>,
    sessions: Arc<dyn SessionStore>,
    users: Arc<dyn UserStore>,
    access: Arc<dyn AccessStore>,
    tokens: Arc<dyn TokenStore>,
    oidc: RwLock<Option<Oidc>>,
    provisioner: Option<Arc<dyn Provisioner>>,
    pairings: Option<Arc<dyn PairingStore>>,
    now: Clock,
    session_ttl: Duration,
    login_path: String,
    /// What the sign-in button names, e.g. the provider's host.
    provider_name: Option<String>,
}

/// The provider pair OIDC login needs; installed and read together.
#[derive(Clone)]
pub(crate) struct Oidc {
    pub(crate) exchanger: Arc<dyn Exchanger>,
    pub(crate) verifier: Arc<dyn Verifier>,
}

/// The default session lifetime is seven days.
pub const DEFAULT_SESSION_TTL: Duration = Duration::days(7);

impl Service {
    /// Returns a service for the given base domain. The session cookie is
    /// issued for the base domain and is therefore valid on every
    /// subdomain (SPEC 13).
    pub fn new(
        base_domain: impl Into<String>,
        users: Arc<dyn UserStore>,
        access: Arc<dyn AccessStore>,
        tokens: Arc<dyn TokenStore>,
    ) -> Self {
        let base_domain = base_domain
            .into()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        Self {
            instance_domain: base_domain.clone(),
            instance_names: None,
            base_domain,
            sessions: Arc::new(MemorySessionStore::new()),
            users,
            access,
            tokens,
            oidc: RwLock::new(None),
            provisioner: None,
            pairings: None,
            now: Arc::new(OffsetDateTime::now_utc),
            session_ttl: DEFAULT_SESSION_TTL,
            login_path: "/login".to_string(),
            provider_name: None,
        }
    }

    /// Replaces the default in-memory session store.
    #[must_use]
    pub fn with_session_store(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.sessions = store;
        self
    }

    /// Injects the time source, for deterministic callers and tests.
    #[must_use]
    pub fn with_clock<F>(mut self, now: F) -> Self
    where
        F: Fn() -> OffsetDateTime + Send + Sync + 'static,
    {
        self.now = Arc::new(now);
        self
    }

    /// Sets the session lifetime.
    #[must_use]
    pub fn with_session_ttl(mut self, duration: Duration) -> Self {
        self.session_ttl = duration;
        self
    }

    /// Injects the OAuth2 exchanger and ID token verifier. Wire one
    /// [`ProviderClient`] for both in production; tests pass fakes.
    #[must_use]
    pub fn with_oidc(self, exchanger: Arc<dyn Exchanger>, verifier: Arc<dyn Verifier>) -> Self {
        self.install_oidc(exchanger, verifier);
        self
    }

    /// Wires the provider into a running service, so a background discovery
    /// retry can enable login once the provider comes up.
    pub fn install_oidc(&self, exchanger: Arc<dyn Exchanger>, verifier: Arc<dyn Verifier>) {
        *self.oidc.write().unwrap_or_else(PoisonError::into_inner) = Some(Oidc {
            exchanger,
            verifier,
        });
    }

    /// A clone, so no lock guard is held across the login flow's awaits.
    pub(crate) fn oidc(&self) -> Option<Oidc> {
        self.oidc
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Injects the account provisioner. With one wired, a verified login
    /// whose subject is unknown creates the account (SPEC 13); without
    /// one, that login is refused, which is how an operator closes
    /// signups.
    #[must_use]
    pub fn with_provisioner(mut self, provisioner: Arc<dyn Provisioner>) -> Self {
        self.provisioner = Some(provisioner);
        self
    }

    /// Sets the domain instances publish under (SPEC 7.1). An empty value
    /// leaves it equal to the base domain.
    #[must_use]
    pub fn with_instance_domain(mut self, domain: impl Into<String>) -> Self {
        let domain = domain.into().trim_end_matches('.').to_ascii_lowercase();
        if !domain.is_empty() {
            self.instance_domain = domain;
        }
        self
    }

    /// Supplies the instance lookup the post-login redirect check needs
    /// (SPEC 13).
    #[must_use]
    pub fn with_instance_names(mut self, names: Arc<dyn InstanceNames>) -> Self {
        self.instance_names = Some(names);
        self
    }

    /// Injects the pairing store behind the SSH key-linking page.
    #[must_use]
    pub fn with_pairings(mut self, pairings: Arc<dyn PairingStore>) -> Self {
        self.pairings = Some(pairings);
        self
    }

    /// Sets the path unauthenticated browser requests redirect to.
    #[must_use]
    pub fn with_login_path(mut self, path: impl Into<String>) -> Self {
        self.login_path = path.into();
        self
    }

    /// Names the identity provider on the sign-in button ("Sign in with
    /// id.example.org"). Without it the button says "Sign in".
    #[must_use]
    pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.provider_name = if name.is_empty() { None } else { Some(name) };
        self
    }
}

/// Returns a 256-bit opaque random value in URL-safe base64.
fn random_token() -> String {
    // An OS entropy failure panics; auth cannot continue without it.
    let mut bytes = [0_u8; 32];
    rand::fill(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

const COOKIE_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'%')
    .add(b',')
    .add(b';')
    .add(b'\\');

fn encode_cookie_value(value: &str) -> String {
    utf8_percent_encode(value, COOKIE_ENCODE_SET).to_string()
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(candidate, value)| {
            (candidate == name)
                .then(|| {
                    percent_decode_str(value)
                        .decode_utf8()
                        .ok()
                        .map(|v| v.into_owned())
                })
                .flatten()
        })
}

fn query_value(uri: &http::Uri, name: &str) -> Option<String> {
    url::form_urlencoded::parse(uri.query()?.as_bytes())
        .find_map(|(key, value)| (key == name).then(|| value.into_owned()))
}

fn text_response(status: StatusCode, message: impl Into<String>) -> HttpResponse {
    let mut response = Response::new(message.into());
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn html_response(status: StatusCode, body: impl Into<String>) -> HttpResponse {
    let mut response = Response::new(body.into());
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
}

fn redirect_response(location: &str) -> HttpResponse {
    let Ok(location) = HeaderValue::from_str(location) else {
        return text_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid redirect target\n",
        );
    };
    let mut response = Response::new(String::new());
    *response.status_mut() = StatusCode::FOUND;
    response.headers_mut().insert(LOCATION, location);
    response
}

fn append_cookie(response: &mut HttpResponse, cookie: HeaderValue) {
    response.headers_mut().append(SET_COOKIE, cookie);
}

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod provider_name_tests {
    use super::*;
    use crate::test_support::new_oidc_service_with_signups;

    #[test]
    fn the_provider_name_is_escaped_on_the_button() {
        let test = new_oidc_service_with_signups();
        let service = test.service.with_provider_name("id.<example>");
        assert!(
            service
                .splash_page()
                .contains("Sign in with id.&lt;example&gt;")
        );
        let plain = Service::new(
            "b.example",
            service.users.clone(),
            service.access.clone(),
            service.tokens.clone(),
        )
        .with_provider_name("");
        assert!(plain.splash_page().contains(">Sign in</a>"));
    }
}
