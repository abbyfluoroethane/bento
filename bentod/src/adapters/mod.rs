//! Adapters between each crate's own seam traits and the concrete store,
//! lifecycle manager, and runners. Each crate declares the narrow trait it
//! needs; only `bentod` knows the concrete types, and only here.

mod accounts;
mod api_store;
mod auth;
mod backend;
mod fleet;
mod images;
mod lifecycle_store;
mod mcp;
mod proxy;
mod ssh;

pub(crate) use accounts::{AccountProvisioner, NetworkEnsurer, operator_predicate, user_network};
pub(crate) use api_store::ApiStore;
pub(crate) use auth::{
    AuthAccess, AuthInstanceNames, AuthPairings, AuthTokens, AuthUsers, Authenticator,
    access_status,
};
pub(crate) use backend::{ApiBackend, Backend, CliBackend};
pub(crate) use fleet::{RunnerFleet, RunnerRestore};
pub(crate) use images::ImageDb;
pub(crate) use lifecycle_store::{LifecycleStore, LocalCapacity};
pub(crate) use mcp::{McpCaller, McpViewers};
pub(crate) use proxy::{ProxySource, RemoteSession};
pub(crate) use ssh::{CliRunner, Console, Linker, Starter};

#[cfg(test)]
mod tests;
