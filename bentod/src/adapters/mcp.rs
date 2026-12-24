//! What the MCP connector needs from the controller.

use std::sync::Arc;

use async_trait::async_trait;
use bento_api::BackendError as ApiError;
use bento_mcp::Viewer;
use bento_store::Store;
use bento_types::{User, UserId};

/// Tells the connector who is signed in to the dashboard, and whether the
/// account behind a token still exists.
pub(crate) struct McpViewers {
    pub(crate) service: Arc<bento_auth::Service>,
    pub(crate) store: Store,
}

#[async_trait]
impl bento_mcp::Viewers for McpViewers {
    /// The session cookie only. An API token is not a person at the
    /// dashboard, and approving an app is a person's decision.
    async fn session(&self, headers: &http::HeaderMap) -> Option<Viewer> {
        let session = self.service.session_from_headers(headers).await?;
        self.by_id(session.user_id.0).await
    }

    async fn by_id(&self, id: i64) -> Option<Viewer> {
        let user = self.store.user_by_id(UserId(id)).await.ok()?;
        Some(Viewer {
            id: user.id.0,
            name: user.name,
        })
    }
}

/// The authenticator of the API copy that the connector's tools call. It
/// believes the header the connector sets, which is safe only because that
/// copy is handed to the connector and never served: nothing outside the
/// process can send it a request.
pub(crate) struct McpCaller {
    pub(crate) store: Store,
}

#[async_trait]
impl bento_api::Authenticator for McpCaller {
    async fn user_from_headers(&self, headers: &http::HeaderMap) -> Result<User, ApiError> {
        let id = headers
            .get(bento_mcp::USER_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok())
            .ok_or_else(|| ApiError::other(bento_auth::Error::Unauthenticated))?;
        self.store
            .user_by_id(UserId(id))
            .await
            .map_err(super::api_store::backend_error)
    }
}
