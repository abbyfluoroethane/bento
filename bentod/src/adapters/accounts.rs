//! Account creation and per-user networks.

use std::{collections::HashSet, sync::Arc};

use async_trait::async_trait;
use bento_auth::BackendError;
use bento_hypervisor::NetworkManager;
use bento_network::{Plan, UserNetwork};
use bento_store::Store;
use bento_types::{Ipv4Prefix, User};

use super::auth::backend;
use crate::firewall::Firewall;

#[async_trait]
/// Defines a libvirt network if it is missing.
pub(crate) trait NetworkEnsurer: Send + Sync {
    async fn ensure_network(&self, name: &str, xml: &str) -> anyhow::Result<()>;
}

#[async_trait]
impl NetworkEnsurer for bento_hypervisor::Client {
    async fn ensure_network(&self, name: &str, xml: &str) -> anyhow::Result<()> {
        Ok(NetworkManager::ensure_network(self, name, xml).await?)
    }
}

/// Creates the account behind a verified OIDC identity (SPEC 13.1): the users
/// row, its `/24`, and its libvirt network. The only thing that creates a
/// user; it never creates instances.
pub(crate) struct AccountProvisioner {
    pub(crate) store: Store,
    pub(crate) plan: Plan,
    pub(crate) networks: Option<Arc<dyn NetworkEnsurer>>,
    pub(crate) firewall: Option<Arc<Firewall>>,
}

#[async_trait]
impl bento_auth::Provisioner for AccountProvisioner {
    async fn provision(&self, account: bento_auth::NewAccount) -> Result<User, BackendError> {
        // The name comes from provider claims; the store suffixes a collision.
        let user = self
            .store
            .register_user_with_available_name(
                &account.preferred_name,
                &account.email,
                Some(account.oidc_subject),
                self.plan.range(),
            )
            .await
            .map_err(backend)?;
        self.settle(&user).await;
        Ok(user)
    }
}

impl AccountProvisioner {
    /// Defines the user's network and reloads the firewall. Neither failure
    /// blocks the account; convergence retries both (SPEC 9.8).
    async fn settle(&self, user: &User) {
        let network = match user_network(self.plan, user.subnet) {
            Ok(network) => network,
            Err(error) => {
                tracing::warn!(user = %user.name, %error, "new account: no network plan");
                return;
            }
        };
        match (&self.networks, network.xml()) {
            (Some(networks), Ok(xml)) => {
                if let Err(error) = networks.ensure_network(&network.name, &xml).await {
                    tracing::warn!(
                        user = %user.name,
                        network = %network.name,
                        %error,
                        "new account: user network not defined yet; the control plane will retry"
                    );
                }
            }
            (None, _) => tracing::warn!(
                user = %user.name,
                "new account: no libvirt connection; the control plane will define the user network"
            ),
            (_, Err(error)) => {
                tracing::warn!(user = %user.name, %error, "new account: network xml");
            }
        }
        if let Some(firewall) = &self.firewall
            && let Err(error) = firewall.reload().await
        {
            tracing::warn!(
                user = %user.name,
                %error,
                "new account: firewall reload failed; the control plane will retry"
            );
        }
    }
}

/// The libvirt network of a user's subnet (SPEC 9.1).
pub(crate) fn user_network(plan: Plan, subnet: Ipv4Prefix) -> anyhow::Result<UserNetwork> {
    let index = plan.index(subnet)?;
    Ok(UserNetwork::new(plan, index)?)
}

/// The operator names as a set (SPEC 19.6).
pub(crate) fn operator_predicate(names: &[String]) -> HashSet<String> {
    names.iter().cloned().collect()
}
