//! The content-addressed image store of one machine: fetching the source for
//! its architecture and creating qcow2 overlays (SPEC 7, 6.3).

mod fetch;
mod overlay;
mod store;

pub use fetch::{DOWNLOAD_PREFIX, Fetched, stale_downloads};
pub use store::{
    CommandRunner, DB, Doer, DynError, Error, ReqwestClient, Result, RunError, Runner, Store,
};

#[cfg(test)]
mod test_support;
