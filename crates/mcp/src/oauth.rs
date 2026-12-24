//! The OAuth 2.1 authorization server.
//!
//! The protocol is the `oauth-as` library's. This file configures it for
//! Bento and gives it the three things it cannot have of its own: storage
//! (`storage.rs`), who is signed in (the header below, set by `lib.rs`
//! from the dashboard session), and consent (`consent.rs`).

use std::sync::Arc;
use std::time::Duration;

use http::HeaderMap;
use oauth_as::events::{Event, EventSink};
use oauth_as::http::{AuthorizationService, ServiceBuilder};
use oauth_as::rate_limit::{FixedWindowRateLimiter, RateLimitConfig};
use oauth_as::registration::{
    RegistrationAttempt, RegistrationConfig, RegistrationDecision, RegistrationPolicy,
};
use oauth_as::scope::ScopeSet;
use oauth_as::server::{AuthorizationServer, ServerConfig, SystemClock};

use crate::consent::Consents;
use crate::storage::SqliteStorage;

pub(crate) type Server = AuthorizationServer<SqliteStorage>;
pub(crate) type Service = AuthorizationService<SqliteStorage, SystemClock>;

/// Carries the signed-in account's id to the library's subject resolver.
/// `lib.rs` removes it from every request that arrives and sets it only
/// after it has read the dashboard session, so a client cannot supply it.
pub(crate) const SUBJECT_HEADER: &str = "x-bento-oauth-subject";

/// The one scope. A connected app acts as the account that approved it,
/// with that account's access and no more.
pub(crate) const SCOPE: &str = "bento";

/// An access token is good for an hour. The client renews it with its
/// refresh token, which is replaced at each use.
const ACCESS_TOKEN_TTL: Duration = Duration::from_secs(60 * 60);
/// A connection lasts this long from the day it was approved. After that
/// the person approves the app again.
pub(crate) const REFRESH_TOKEN_TTL: Duration = Duration::from_secs(90 * 24 * 60 * 60);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the OAuth server could not be configured: {0}")]
    Config(String),
}

/// Where a client may be sent back to. `https`, or `http` on this machine
/// for an app that listens on a local port (RFC 8252 section 7.3). Anything
/// else could deliver the code to whoever registered the scheme.
pub(crate) fn redirect_allowed(uri: &str) -> bool {
    let Ok(parsed) = uri.parse::<http::Uri>() else {
        return false;
    };
    let Some(host) = parsed.host() else {
        return false;
    };
    // `userinfo@host` shows one host and goes to another.
    if parsed
        .authority()
        .is_some_and(|authority| authority.as_str().contains('@'))
    {
        return false;
    }
    match parsed.scheme_str() {
        Some("https") => true,
        Some("http") => matches!(host, "localhost" | "127.0.0.1" | "[::1]"),
        _ => false,
    }
}

/// Anyone may register a client: that is how an MCP client introduces
/// itself, and a registered client can do nothing until a signed-in person
/// approves it. What is checked is where it asks to be sent back to.
struct OpenRegistration;

impl RegistrationPolicy for OpenRegistration {
    fn authorize(&self, attempt: &RegistrationAttempt<'_>) -> RegistrationDecision {
        let uris = &attempt.metadata.redirect_uris;
        if uris.is_empty() || !uris.iter().all(|uri| redirect_allowed(uri)) {
            return RegistrationDecision::Deny;
        }
        RegistrationDecision::Allow
    }
}

/// The library logs nothing itself. Its events go to the journal, and the
/// two that mean a credential is in two places are warnings.
struct Journal;

impl EventSink for Journal {
    fn on_event(&self, event: Event<'_>) {
        match event {
            Event::RefreshTokenReuseDetected { .. }
            | Event::AuthorizationCodeReplayDetected { .. } => {
                tracing::warn!(
                    ?event,
                    "an OAuth credential was presented twice; its grant is revoked"
                );
            }
            other => tracing::debug!(event = ?other, "oauth"),
        }
    }
}

fn subject(headers: &HeaderMap) -> Option<String> {
    headers
        .get(SUBJECT_HEADER)?
        .to_str()
        .ok()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// The issuer and every endpoint, from the dashboard's own origin.
pub(crate) fn build(
    base_url: &str,
    mcp_url: &str,
    storage: SqliteStorage,
    consents: Arc<Consents>,
) -> Result<(Arc<Server>, Service), Error> {
    let issuer = base_url.trim_end_matches('/');
    let at = |path: &str| Some(format!("{issuer}/oauth/{path}"));

    let mut config = ServerConfig::new(issuer, format!("{issuer}/oauth/device"));
    config.authorization_endpoint = at("authorize");
    config.token_endpoint = at("token");
    config.device_authorization_endpoint = at("device_authorization");
    config.introspection_endpoint = at("introspect");
    config.revocation_endpoint = at("revoke");
    config.scopes_supported = Some(vec![SCOPE.to_owned()]);
    // A token may be asked for this server's MCP endpoint and nothing else
    // (RFC 8707).
    config.allowed_resources = Some(vec![mcp_url.into()].into_boxed_slice());
    config.access_token_ttl = ACCESS_TOKEN_TTL;
    config.refresh_token_ttl = Some(REFRESH_TOKEN_TTL);

    let scopes = ScopeSet::from_tokens([SCOPE]).map_err(|e| Error::Config(format!("{e:?}")))?;
    let mut registration = RegistrationConfig::new();
    registration.registration_endpoint = at("register");
    registration.allowed_scopes = scopes;
    // No endpoint to read or change a registration afterwards.
    registration.management_enabled = false;
    config.registration = Some(Box::new(registration));

    let server = AuthorizationServer::new(config, storage)
        .with_event_sink(Box::new(Journal))
        .with_rate_limiter(Box::new(FixedWindowRateLimiter::with_config(
            RateLimitConfig::default(),
        )))
        .with_registration_policy(Box::new(OpenRegistration));
    let server = Arc::new(server);

    let service = ServiceBuilder::new(server.clone())
        .with_subject_resolver(subject)
        .with_approval_resolver(move |request| consents.decide(request))
        .build()
        .map_err(|e| Error::Config(format!("{e:?}")))?;
    Ok((server, service))
}

#[cfg(test)]
mod tests {
    use super::redirect_allowed;

    #[test]
    fn a_client_is_sent_back_over_https_or_to_this_machine_only() {
        for allowed in [
            "https://claude.ai/api/mcp/auth_callback",
            "http://localhost:53682/callback",
            "http://127.0.0.1:8080/cb",
            "http://[::1]:8080/cb",
        ] {
            assert!(redirect_allowed(allowed), "{allowed}");
        }
        for refused in [
            "http://example.org/cb",
            "http://localhost.example.org/cb",
            "https://user@example.org/cb",
            "http://localhost@example.org/cb",
            "javascript:alert(1)",
            "myapp://callback",
            "/relative",
            "",
        ] {
            assert!(!redirect_allowed(refused), "{refused}");
        }
    }
}
