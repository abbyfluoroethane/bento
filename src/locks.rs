//! One lock for each VM, so that one thing at a time happens to it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::OwnedMutexGuard;

use crate::types::VmId;

#[derive(Default)]
pub struct VmLocks(Mutex<HashMap<VmId, Arc<tokio::sync::Mutex<()>>>>);

impl VmLocks {
    fn of(&self, id: VmId) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(locks.entry(id).or_default())
    }

    pub async fn hold(&self, id: VmId) -> OwnedMutexGuard<()> {
        self.of(id).lock_owned().await
    }

    /// `None` when something happens to the VM now.
    pub fn try_hold(&self, id: VmId) -> Option<OwnedMutexGuard<()>> {
        self.of(id).try_lock_owned().ok()
    }
}
