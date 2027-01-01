//! One lock for each VM, so that one thing at a time happens to it.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use tokio::sync::OwnedMutexGuard;

use crate::types::{VmId, lock_unpoison};

pub type VmLocks = Locks<VmId>;

/// One lock for each key.
pub struct Locks<K>(Mutex<HashMap<K, Arc<tokio::sync::Mutex<()>>>>);

impl<K> Default for Locks<K> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K: Eq + Hash> Locks<K> {
    fn of(&self, id: K) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = lock_unpoison(&self.0);
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(locks.entry(id).or_default())
    }

    pub async fn hold(&self, id: K) -> OwnedMutexGuard<()> {
        self.of(id).lock_owned().await
    }

    /// `None` when something happens to it now.
    pub fn try_hold(&self, id: K) -> Option<OwnedMutexGuard<()>> {
        self.of(id).try_lock_owned().ok()
    }
}
