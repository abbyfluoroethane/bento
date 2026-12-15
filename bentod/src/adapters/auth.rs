//! Stores and the authenticator behind dashboard login and bearer tokens.

use std::sync::Arc;

use async_trait::async_trait;
use bento_api::BackendError as ApiError;
use bento_auth::{BackendError, TokenLookup};
use bento_store::{Error as StoreError, Store};
use bento_types::{InstanceId, Token, User, UserId};
use http::StatusCode;
use time::OffsetDateTime;

/// Resolves a label to an instance for the post-login redirect check
/// (SPEC 13). A store error reads as "no such instance", which fails closed.
pub(crate) struct AuthInstanceNames(pub(crate) Store);

#[async_trait]
impl bento_auth::InstanceNames for AuthInstanceNames {
    async fn exists(&self, name: &str) -> bool {
        self.0.instance_by_name(name).await.is_ok()
    }
}

/// Account lookups for the login flow.
pub(crate) struct AuthUsers(pub(crate) Store);

#[async_trait]
impl bento_auth::UserStore for AuthUsers {
    async fn user_by_oidc_subject(&self, subject: &str) -> Result<Option<User>, BackendError> {
        if subject.is_empty() {
            return Ok(None);
        }
        match self.0.user_by_oidc_subject(subject).await {
            Ok(user) => Ok(Some(user)),
            Err(StoreError::NotFound) => Ok(None),
            Err(error) => Err(backend(error)),
        }
    }

    async fn user_by_id(&self, id: UserId) -> Result<Option<User>, BackendError> {
        match self.0.user_by_id(id).await {
            Ok(user) => Ok(Some(user)),
            Err(StoreError::NotFound) => Ok(None),
            Err(error) => Err(backend(error)),
        }
    }
}

/// Key-linking pairings (SPEC 13.2).
pub(crate) struct AuthPairings(pub(crate) Store);

#[async_trait]
impl bento_auth::PairingStore for AuthPairings {
    async fn pairing_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<bento_types::Pairing>, BackendError> {
        match self.0.pairing_by_token_hash(token_hash).await {
            Ok(pairing) => Ok(Some(pairing)),
            Err(StoreError::NotFound) => Ok(None),
            Err(error) => Err(backend(error)),
        }
    }

    async fn link_pairing(
        &self,
        id: i64,
        user_id: UserId,
    ) -> Result<bento_auth::LinkOutcome, BackendError> {
        use bento_auth::LinkOutcome;
        match self.0.link_pairing(id, user_id).await {
            Ok(_) => Ok(LinkOutcome::Linked),
            // A lost race, an expiry, and a missing row all read as gone.
            Err(StoreError::NotFound) => Ok(LinkOutcome::Gone),
            // The key was registered after this pairing began (SPEC 13).
            Err(StoreError::SshKeyTaken) => Ok(LinkOutcome::KeyTaken),
            Err(error) => Err(backend(error)),
        }
    }
}

/// Instance access checks.
pub(crate) struct AuthAccess(pub(crate) Store);

#[async_trait]
impl bento_auth::AccessStore for AuthAccess {
    async fn has_access(&self, uuid: InstanceId, user_id: UserId) -> Result<bool, BackendError> {
        // The website is the lowest level: any share opens it (SPEC 13.6).
        self.0.may_visit(uuid, user_id).await.map_err(backend)
    }
}

/// API tokens (SPEC 13.4).
pub(crate) struct AuthTokens(pub(crate) Store);

#[async_trait]
impl bento_auth::TokenStore for AuthTokens {
    async fn create_token(
        &self,
        user_id: UserId,
        hash: &str,
        expires_at: Option<OffsetDateTime>,
    ) -> Result<Token, BackendError> {
        let id = self
            .0
            .create_token(user_id, hash, expires_at)
            .await
            .map_err(backend)?;
        Ok(Token {
            id,
            user_id,
            hash: hash.to_owned(),
            expires_at,
        })
    }
    async fn token_by_hash(&self, hash: &str) -> Result<TokenLookup, BackendError> {
        match self.0.token_by_hash(hash).await {
            Ok(token) => Ok(TokenLookup::Found(token)),
            Err(StoreError::NotFound) => Ok(TokenLookup::NotFound),
            Err(error) => Err(backend(error)),
        }
    }
    async fn delete_token(&self, id: i64) -> Result<(), BackendError> {
        match self.0.delete_token_by_id(id).await {
            Ok(()) | Err(StoreError::NotFound) => Ok(()),
            Err(error) => Err(backend(error)),
        }
    }
}

/// Wraps a store error as the auth crate's backend failure.
pub(super) fn backend(error: impl std::error::Error + Send + Sync + 'static) -> BackendError {
    BackendError(Box::new(error))
}

/// Resolves the user behind an API request's token or cookie.
pub(crate) struct Authenticator {
    pub(crate) service: Arc<bento_auth::Service>,
    pub(crate) store: Store,
}

#[async_trait]
impl bento_api::Authenticator for Authenticator {
    async fn user_from_headers(&self, headers: &http::HeaderMap) -> Result<User, ApiError> {
        // A bearer token wins over a cookie, and a bad one is refused rather
        // than replaced by the cookie (SPEC 13.4).
        if let Some(plaintext) = bento_auth::bearer_token(headers) {
            let token = self
                .service
                .authenticate_token(plaintext)
                .await
                .map_err(ApiError::other)?;
            return self
                .store
                .user_by_id(token.user_id)
                .await
                .map_err(super::api_store::backend_error);
        }
        if let Some(session) = self.service.session_from_headers(headers).await {
            return self
                .store
                .user_by_id(session.user_id)
                .await
                .map_err(super::api_store::backend_error);
        }
        Err(ApiError::other(bento_auth::Error::Unauthenticated))
    }
}

/// The status of `/access/{uuid}`, which the proxy asks per request
/// (SPEC 11.4).
pub(crate) async fn access_status(
    service: &bento_auth::Service,
    headers: &http::HeaderMap,
    uuid: &str,
) -> StatusCode {
    let Ok(uuid) = uuid.parse::<InstanceId>() else {
        // A malformed id names no instance; the answer still tells a signed-in
        // caller (403) from a stranger (401).
        let signed_in = if let Some(plaintext) = bento_auth::bearer_token(headers) {
            service.authenticate_token(plaintext).await.is_ok()
        } else {
            service.session_from_headers(headers).await.is_some()
        };
        return if signed_in {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::UNAUTHORIZED
        };
    };
    // Token first, as in `user_from_headers`; a bad token does not fall back
    // to a cookie.
    let result = if let Some(plaintext) = bento_auth::bearer_token(headers) {
        match service.authenticate_token(plaintext).await {
            Ok(token) => service.authorize_user(token.user_id, uuid).await,
            Err(_) => Err(bento_auth::Error::Unauthenticated),
        }
    } else {
        service.authorize_request(headers, uuid).await.map(|_| ())
    };
    match result {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(bento_auth::Error::Forbidden) => StatusCode::FORBIDDEN,
        _ => StatusCode::UNAUTHORIZED,
    }
}
