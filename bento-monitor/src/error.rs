//! What a reading of the host can fail with. The screen prints the message.

use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("not read yet")]
    NotRead,
    #[error(
        "the configuration has not loaded, so nothing here knows where the deployment state is. \
         The Config tab says why."
    )]
    NoConfig,
    #[error(
        "no controller database at {0}.\nA machine that holds only guests has none: the controller keeps it."
    )]
    NoControllerDb(String),
    #[error(
        "no fence database at {0}.\nThe runner service writes it when it first answers a controller."
    )]
    NoFenceDb(String),
    #[error("{path}: {source}")]
    Open {
        path: String,
        #[source]
        source: bento_store::Error,
    },
    #[error("{path}: {source}")]
    Fence {
        path: String,
        #[source]
        source: rusqlite::Error,
    },
    #[error(transparent)]
    Store(#[from] bento_store::Error),
    #[error(transparent)]
    Config(#[from] bento_config::Error),
    #[error(transparent)]
    Libvirt(#[from] bento_hypervisor::Error),
    #[error("libvirt did not answer in {}s", .0.as_secs())]
    LibvirtTimeout(Duration),
}
