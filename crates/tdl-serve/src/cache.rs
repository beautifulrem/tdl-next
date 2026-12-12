use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};

use bytes::Bytes;
use tdl_engine::{EngineHandle, ServeMediaEntry, ServeMediaRangeReader};
use tdl_protocol::TakeoutSessionId;
use tokio::sync::watch;

use crate::error::ServeError;

pub(crate) type BlockKey = (i64, i32, u64);
type InFlightReceiver = watch::Receiver<Option<BlockFetchOutcome>>;

#[derive(Debug, Clone)]
pub(crate) enum BlockFetchOutcome {
    Ready(Bytes),
    Failed(ServeError),
    Canceled,
}

const MAX_CACHE_ENTRIES: usize = 4096;

#[derive(Debug)]
struct CacheEntry {
    data: Bytes,
    last_used: u64,
}

#[derive(Debug, Default)]
struct CacheInner {
    map: HashMap<BlockKey, CacheEntry>,
    total_bytes: usize,
    cap_bytes: usize,
    clock: u64,
}

impl CacheInner {
    fn new(cap_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            total_bytes: 0,
            cap_bytes,
            clock: 0,
        }
    }

    fn get(&mut self, key: BlockKey) -> Option<Bytes> {
        self.clock = self.clock.wrapping_add(1);
        let entry = self.map.get_mut(&key)?;
        entry.last_used = self.clock;
        Some(entry.data.clone())
    }

    fn insert(&mut self, key: BlockKey, data: Bytes) {
        if self.cap_bytes == 0 || data.is_empty() || data.len() > self.cap_bytes {
            return;
        }
        if let Some(old) = self.map.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.data.len());
        }
        while !self.map.is_empty()
            && (self.map.len() >= MAX_CACHE_ENTRIES
                || self.total_bytes.saturating_add(data.len()) > self.cap_bytes)
        {
            let oldest = self
                .map
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(&key, _)| key);
            let Some(oldest) = oldest else {
                break;
            };
            if let Some(evicted) = self.map.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.data.len());
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(data.len());
        self.map.insert(
            key,
            CacheEntry {
                data,
                last_used: self.clock,
            },
        );
    }
}

#[derive(Debug)]
struct CacheState {
    lru: CacheInner,
    in_flight: HashMap<BlockKey, InFlightReceiver>,
}

pub(crate) enum BlockFetchSlot {
    Cached(Bytes),
    Leader(InFlightLeaderGuard),
    Waiter(InFlightReceiver),
}

pub(crate) struct InFlightLeaderGuard {
    state: Arc<StdMutex<CacheState>>,
    key: BlockKey,
    tx: watch::Sender<Option<BlockFetchOutcome>>,
    completed: bool,
}

impl InFlightLeaderGuard {
    pub(crate) fn complete(mut self, data: Bytes) {
        self.publish(BlockFetchOutcome::Ready(data));
    }

    pub(crate) fn fail(mut self, error: ServeError) {
        self.publish(BlockFetchOutcome::Failed(error));
    }

    fn publish(&mut self, outcome: BlockFetchOutcome) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let BlockFetchOutcome::Ready(data) = &outcome {
                st.lru.insert(self.key, data.clone());
            }
            st.in_flight.remove(&self.key);
            self.completed = true;
        }
        let _ = self.tx.send(Some(outcome));
    }
}

impl Drop for InFlightLeaderGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.publish(BlockFetchOutcome::Canceled);
        }
    }
}

/// Global byte-capped LRU block cache keyed strictly by `(dialog_id, message_id, block_start)`,
/// with per-block singleflight coalescing for concurrent cold-cache HTTP `Range` requests.
#[derive(Debug, Clone)]
pub(crate) struct ServerChunkCache {
    state: Arc<StdMutex<CacheState>>,
}

impl ServerChunkCache {
    /// Creates a cache bounded by `cap_bytes` (`0` disables caching).
    pub(crate) fn new(cap_bytes: usize) -> Self {
        Self {
            state: Arc::new(StdMutex::new(CacheState {
                lru: CacheInner::new(cap_bytes),
                in_flight: HashMap::new(),
            })),
        }
    }

    pub(crate) fn acquire_block_slot(
        &self,
        dialog_id: i64,
        message_id: i32,
        block_start: u64,
        expected_len: usize,
    ) -> BlockFetchSlot {
        let key = (dialog_id, message_id, block_start);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = st.lru.get(key)
            && cached.len() == expected_len
        {
            return BlockFetchSlot::Cached(cached);
        }
        if let Some(rx) = st.in_flight.get(&key) {
            return BlockFetchSlot::Waiter(rx.clone());
        }
        let (tx, rx) = watch::channel(None);
        st.in_flight.insert(key, rx);
        BlockFetchSlot::Leader(InFlightLeaderGuard {
            state: Arc::clone(&self.state),
            key,
            tx,
            completed: false,
        })
    }

    /// Looks up a cached aligned block for `(dialog_id, message_id, block_start)`.
    #[cfg(test)]
    fn get(&self, dialog_id: i64, message_id: i32, block_start: u64) -> Option<Bytes> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lru
            .get((dialog_id, message_id, block_start))
    }

    /// Inserts an aligned block, evicting LRU entries if needed to stay within `cap_bytes`.
    #[cfg(test)]
    fn insert(&self, dialog_id: i64, message_id: i32, block_start: u64, data: Bytes) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lru
            .insert((dialog_id, message_id, block_start), data);
    }

    /// Returns the total cached payload bytes currently retained.
    #[cfg(test)]
    fn total_bytes(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lru
            .total_bytes
    }
}

type ReaderMap = HashMap<(i64, i32), Arc<ServeMediaRangeReader>>;

/// Shared registry of [`ServeMediaRangeReader`] instances keyed by `(dialog_id, message_id)`.
///
/// Reuses readers across HTTP requests (preserving refreshed `FileLocation` and CDN redirects)
/// with per-reader cache disabled (`cache_cap_bytes = 0`) so memory stays bounded by [`ServerChunkCache`].
#[derive(Debug, Default)]
pub(crate) struct ReaderRegistry {
    readers: StdMutex<ReaderMap>,
}

impl ReaderRegistry {
    /// Returns the shared reader for `(entry.dialog_id, entry.message_id)`, creating it on
    /// first use. Opening a reader only builds a handle, so the lock is never held across I/O.
    pub(crate) fn get_or_open(
        &self,
        entry: &ServeMediaEntry,
        engine: &EngineHandle,
        takeout_id: Option<TakeoutSessionId>,
    ) -> Arc<ServeMediaRangeReader> {
        let mut readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        let reader = readers
            .entry((entry.dialog_id, entry.message_id))
            .or_insert_with(|| {
                Arc::new(engine.open_serve_reader_with_options(entry.clone(), takeout_id))
            });
        Arc::clone(reader)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_chunk_cache_evicts_lru_and_never_collides_keys() {
        let cache = ServerChunkCache::new(1024);
        let a = Bytes::from(vec![0x11u8; 512]);
        let b = Bytes::from(vec![0x22u8; 512]);
        let c = Bytes::from(vec![0x33u8; 512]);

        // (200, 111) vs (2001, 11) must not collide!
        cache.insert(200, 111, 0, a.clone());
        cache.insert(2001, 11, 0, b.clone());
        assert_eq!(cache.total_bytes(), 1024);
        assert_eq!(cache.get(200, 111, 0).as_ref(), Some(&a));
        assert_eq!(cache.get(2001, 11, 0).as_ref(), Some(&b));

        // Touch (200, 111, 0) so (2001, 11, 0) is LRU and gets evicted on next insert.
        let _ = cache.get(200, 111, 0);
        cache.insert(3000, 1, 0, c.clone());
        assert!(cache.total_bytes() <= 1024);
        assert_eq!(cache.get(200, 111, 0).as_ref(), Some(&a));
        assert!(cache.get(2001, 11, 0).is_none());
        assert_eq!(cache.get(3000, 1, 0).as_ref(), Some(&c));
    }

    #[test]
    fn server_chunk_cache_bounds_entry_count_and_evicts_lru_entries() {
        let cache = ServerChunkCache::new(1024 * 1024);
        for index in 0..MAX_CACHE_ENTRIES {
            cache.insert(1, 1, index as u64, Bytes::from_static(b"x"));
        }
        let _ = cache.get(1, 1, 0);
        for index in MAX_CACHE_ENTRIES..MAX_CACHE_ENTRIES + 32 {
            cache.insert(1, 1, index as u64, Bytes::from_static(b"x"));
        }
        assert_eq!(cache.total_bytes(), MAX_CACHE_ENTRIES);
        assert!(
            cache.get(1, 1, 0).is_some(),
            "recently used entry must remain"
        );
        assert!(cache.get(1, 1, 1).is_none(), "oldest entry must be evicted");
    }

    #[tokio::test]
    async fn failed_block_leader_publishes_the_error_to_waiters() {
        let cache = ServerChunkCache::new(0);
        let BlockFetchSlot::Leader(leader) = cache.acquire_block_slot(1, 1, 0, 2) else {
            panic!("first request must lead");
        };
        let BlockFetchSlot::Waiter(mut waiter) = cache.acquire_block_slot(1, 1, 0, 2) else {
            panic!("second request must wait");
        };
        leader.fail(ServeError::Http("upstream failed".to_string()));
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            waiter.wait_for(Option::is_some),
        )
        .await
        .expect("wait")
        .expect("failure outcome");
        assert!(matches!(
            outcome.as_ref(),
            Some(BlockFetchOutcome::Failed(ServeError::Http(message)))
                if message == "upstream failed"
        ));
        assert!(matches!(
            cache.acquire_block_slot(1, 1, 0, 2),
            BlockFetchSlot::Leader(_)
        ));
    }

    #[tokio::test]
    async fn dropped_block_leader_releases_waiters_and_allows_retry() {
        let cache = ServerChunkCache::new(0);
        let BlockFetchSlot::Leader(leader) = cache.acquire_block_slot(1, 1, 0, 2) else {
            panic!("first request must lead");
        };
        let BlockFetchSlot::Waiter(mut abandoned) = cache.acquire_block_slot(1, 1, 0, 2) else {
            panic!("second request must wait");
        };
        drop(leader);
        let abandoned_outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            abandoned.wait_for(Option::is_some),
        )
        .await
        .expect("abandoned wait")
        .expect("cancel outcome");
        assert!(matches!(
            &*abandoned_outcome,
            Some(BlockFetchOutcome::Canceled)
        ));
        let BlockFetchSlot::Leader(retry) = cache.acquire_block_slot(1, 1, 0, 2) else {
            panic!("abandoned block must allow retry");
        };
        let BlockFetchSlot::Waiter(mut recovered) = cache.acquire_block_slot(1, 1, 0, 2) else {
            panic!("request must join retry");
        };
        let expected = Bytes::from_static(b"ok");
        retry.complete(expected.clone());
        let recovered_outcome = recovered
            .wait_for(Option::is_some)
            .await
            .expect("recovered wait");
        assert!(matches!(
            &*recovered_outcome,
            Some(BlockFetchOutcome::Ready(bytes)) if bytes == &expected
        ));
    }
}
