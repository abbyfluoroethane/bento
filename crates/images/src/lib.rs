//! The content-addressed image store of one machine: fetching a source for
//! this machine's architecture, and qcow2 overlay creation (SPEC sections
//! 5.1 and 5.2).

mod fetch;
mod overlay;
mod store;

pub use fetch::{DOWNLOAD_PREFIX, Fetched, stale_downloads};
pub use store::{
    CommandRunner, DB, Doer, DynError, Error, ReqwestClient, Result, RunError, Runner, Store,
};

#[cfg(test)]
mod test_support;
