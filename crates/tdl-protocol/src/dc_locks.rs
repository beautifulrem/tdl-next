//! Per-DC async mutex map. The main connection, the media lanes, and the CDN client each
//! keep one to serialize their own per-DC key generation and authorization work.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{Mutex, OwnedMutexGuard};

/// Get-or-inserted `Arc<Mutex<()>>` per DC id; [`DcLocks::lock`] takes the per-DC lock
/// and returns an owned guard, so callers hold it with `let _guard = locks.lock(dc).await`.
pub(crate) struct DcLocks(Mutex<HashMap<i32, Arc<Mutex<()>>>>);

impl DcLocks {
    pub(crate) fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    pub(crate) async fn lock(&self, dc_id: i32) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.0.lock().await;
            Arc::clone(
                locks
                    .entry(dc_id)
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        lock.lock_owned().await
    }
}
