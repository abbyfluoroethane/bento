//! Instance lookup and session checks for the HTTP proxy.

use async_trait::async_trait;
use bento_proxy::{Access, ProxyBody, StoreError as ProxyStoreError};
use bento_store::{Error as StoreError, Store};
use bento_types::{Instance, InstanceId};
use http::{Request, StatusCode};

/// Instance lookups for the proxy.
#[derive(Clone)]
pub(crate) struct ProxySource(pub(crate) Store);

#[async_trait]
impl bento_proxy::InstanceSource for ProxySource {
    async fn instance_by_name(&self, name: &str) -> Result<Option<Instance>, ProxyStoreError> {
        match self.0.instance_by_name(name).await {
            Ok(instance) => Ok(Some(instance)),
            Err(StoreError::NotFound) => Ok(None),
            Err(error) => Err(ProxyStoreError(Box::new(error))),
        }
    }
}

#[async_trait]
impl bento_proxy::LastSeenRecorder for ProxySource {
    async fn touch_last_seen(&self, uuid: InstanceId) -> Result<(), ProxyStoreError> {
        self.0
            .touch_last_seen(uuid)
            .await
            .map_err(|error| ProxyStoreError(Box::new(error)))
    }
}

/// Asks the control plane whether a request may reach an instance
/// (SPEC 11.4).
pub(crate) struct RemoteSession {
    pub(crate) base: String,
    pub(crate) client: reqwest::Client,
}

#[async_trait]
impl bento_proxy::SessionChecker for RemoteSession {
    async fn access(&self, request: &Request<ProxyBody>, uuid: InstanceId) -> Access {
        let Ok(url) = reqwest::Url::parse(&format!("{}/access/{uuid}", self.base)) else {
            return Access::Forbidden;
        };
        let mut outbound = self.client.get(url);
        for name in [http::header::COOKIE, http::header::AUTHORIZATION] {
            if let Some(value) = request.headers().get(&name) {
                outbound = outbound.header(name, value);
            }
        }
        match outbound.send().await {
            Ok(response) if response.status().is_success() => Access::Granted,
            Ok(response) if response.status() == StatusCode::UNAUTHORIZED => {
                Access::Unauthenticated
            }
            _ => Access::Forbidden,
        }
    }
}
