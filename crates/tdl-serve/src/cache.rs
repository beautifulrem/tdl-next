use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};

use bytes::Bytes;
use hashlink::LinkedHashMap;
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

#[derive(Debug, Default)]
struct CacheState {
    blocks: LinkedHashMap<BlockKey, Bytes>,
    total_bytes: usize,
    cap_bytes: usize,
    in_flight: HashMap<BlockKey, InFlightReceiver>,
}

impl CacheState {
    fn get(&mut self, key: BlockKey) -> Option<Bytes> {
        self.blocks.to_back(&key).cloned()
    }

    fn insert(&mut self, key: BlockKey, data: Bytes) {
        if data.is_empty() || data.len() > self.cap_bytes {
            return;
        }
        if let Some(old) = self.blocks.remove(&key) {
            self.total_bytes -= old.len();
        }
        let remaining = self.cap_bytes - data.len();
        while self.blocks.len() >= MAX_CACHE_ENTRIES || self.total_bytes > remaining {
            let Some((_, evicted)) = self.blocks.pop_front() else {
                break;
            };
            self.total_bytes -= evicted.len();
        }
        self.total_bytes += data.len();
        self.blocks.insert(key, data);
    }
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
                st.insert(self.key, data.clone());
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
                cap_bytes,
                ..Default::default()
            })),
        }
    }

    pub(crate) fn acquire_block_slot(&self, key: BlockKey, expected_len: usize) -> BlockFetchSlot {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = st.get(key)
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
        let mut cache = CacheState {
            cap_bytes: 1024,
            ..Default::default()
        };
        let a = Bytes::from(vec![0x11u8; 512]);
        let b = Bytes::from(vec![0x22u8; 512]);
        let c = Bytes::from(vec![0x33u8; 512]);

        // (200, 111) vs (2001, 11) must not collide!
        cache.insert((200, 111, 0), a.clone());
        cache.insert((2001, 11, 0), b.clone());
        assert_eq!(cache.total_bytes, 1024);
        assert_eq!(cache.get((200, 111, 0)).as_ref(), Some(&a));
        assert_eq!(cache.get((2001, 11, 0)).as_ref(), Some(&b));

        // Touch (200, 111, 0) so (2001, 11, 0) is LRU and gets evicted on next insert.
        let _ = cache.get((200, 111, 0));
        cache.insert((3000, 1, 0), c.clone());
        assert!(cache.total_bytes <= 1024);
        assert_eq!(cache.get((200, 111, 0)).as_ref(), Some(&a));
        assert!(cache.get((2001, 11, 0)).is_none());
        assert_eq!(cache.get((3000, 1, 0)).as_ref(), Some(&c));
    }

    #[test]
    fn replacement_refreshes_recency_and_accounts_for_bytes_once() {
        let mut cache = CacheState {
            cap_bytes: 6,
            ..Default::default()
        };
        cache.insert((1, 1, 0), Bytes::from_static(b"a"));
        cache.insert((1, 2, 0), Bytes::from_static(b"bb"));
        cache.insert((1, 1, 0), Bytes::from_static(b"aaa"));
        assert_eq!(cache.total_bytes, 5);
        cache.insert((1, 3, 0), Bytes::from_static(b"cc"));
        assert!(cache.get((1, 2, 0)).is_none());
        assert_eq!(cache.total_bytes, 5);
        cache.insert((1, 1, 0), Bytes::from_static(b"too big"));
        assert_eq!(cache.get((1, 1, 0)).as_deref(), Some(&b"aaa"[..]));
        cache.insert((1, 4, 0), Bytes::from_static(b"123456"));
        assert_eq!(cache.total_bytes, 6);
        assert!(cache.get((1, 1, 0)).is_none());
        assert!(cache.get((1, 3, 0)).is_none());
    }

    #[test]
    fn server_chunk_cache_bounds_entry_count_and_evicts_lru_entries() {
        let mut cache = CacheState {
            cap_bytes: 1024 * 1024,
            ..Default::default()
        };
        for index in 0..MAX_CACHE_ENTRIES {
            cache.insert((1, 1, index as u64), Bytes::from_static(b"x"));
        }
        let _ = cache.get((1, 1, 0));
        for index in MAX_CACHE_ENTRIES..MAX_CACHE_ENTRIES + 32 {
            cache.insert((1, 1, index as u64), Bytes::from_static(b"x"));
        }
        assert_eq!(cache.total_bytes, MAX_CACHE_ENTRIES);
        assert!(
            cache.get((1, 1, 0)).is_some(),
            "recently used entry must remain"
        );
        assert!(
            cache.get((1, 1, 1)).is_none(),
            "oldest entry must be evicted"
        );
    }

    fn two_readers(cache: &ServerChunkCache) -> (InFlightLeaderGuard, InFlightReceiver) {
        let acquire = || cache.acquire_block_slot((1, 1, 0), 2);
        let BlockFetchSlot::Leader(leader) = acquire() else {
            panic!("first request must lead");
        };
        let BlockFetchSlot::Waiter(waiter) = acquire() else {
            panic!("second request must wait");
        };
        (leader, waiter)
    }

    #[test]
    fn failed_block_leader_publishes_the_error_to_waiters() {
        let cache = ServerChunkCache::new(0);
        let (leader, waiter) = two_readers(&cache);
        leader.fail(ServeError::Http("upstream failed".into()));
        assert!(matches!(
            waiter.borrow().as_ref(),
            Some(BlockFetchOutcome::Failed(ServeError::Http(message))) if message == "upstream failed"
        ));
        assert!(matches!(
            cache.acquire_block_slot((1, 1, 0), 2),
            BlockFetchSlot::Leader(_)
        ));
    }

    #[test]
    fn dropped_block_leader_releases_waiters_and_allows_retry() {
        let cache = ServerChunkCache::new(0);
        let (leader, abandoned) = two_readers(&cache);
        drop(leader);
        assert!(matches!(
            abandoned.borrow().as_ref(),
            Some(BlockFetchOutcome::Canceled)
        ));
        let (retry, recovered) = two_readers(&cache);
        let expected = Bytes::from_static(b"ok");
        retry.complete(expected.clone());
        assert!(matches!(
            recovered.borrow().as_ref(),
            Some(BlockFetchOutcome::Ready(bytes)) if bytes == &expected
        ));
    }
}
