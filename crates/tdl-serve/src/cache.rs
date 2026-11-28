use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};

use bytes::Bytes;
use tdl_engine::{EngineHandle, ServeMediaEntry, ServeMediaRangeReader};
use tdl_protocol::TakeoutSessionId;
use tokio::sync::{RwLock, watch};

type BlockKey = (i64, i32, u64);
type InFlightReceiver = watch::Receiver<Option<Option<Bytes>>>;

#[derive(Debug, Default)]
struct CacheInner {
    map: HashMap<BlockKey, Bytes>,
    order: VecDeque<BlockKey>,
    total_bytes: usize,
    cap_bytes: usize,
}

impl CacheInner {
    fn new(cap_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            cap_bytes,
        }
    }

    fn get(&mut self, key: BlockKey) -> Option<Bytes> {
        let val = self.map.get(&key).cloned()?;
        self.order.retain(|&k| k != key);
        self.order.push_back(key);
        Some(val)
    }

    fn insert(&mut self, key: BlockKey, data: Bytes) {
        if self.cap_bytes == 0 || data.is_empty() || data.len() > self.cap_bytes {
            return;
        }
        if let Some(old) = self.map.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
            self.order.retain(|&k| k != key);
        }
        while self.total_bytes.saturating_add(data.len()) > self.cap_bytes {
            let Some(evict_key) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.map.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.len());
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(data.len());
        self.order.push_back(key);
        self.map.insert(key, data);
    }
}

#[derive(Debug)]
struct CacheState {
    lru: CacheInner,
    in_flight: HashMap<BlockKey, (u64, InFlightReceiver)>,
    next_gen: u64,
}

pub(crate) enum BlockFetchSlot {
    Cached(Bytes),
    Leader(InFlightLeaderGuard),
    Waiter(InFlightReceiver),
}

pub(crate) struct InFlightLeaderGuard {
    state: Arc<StdMutex<CacheState>>,
    key: BlockKey,
    gen_id: u64,
    tx: watch::Sender<Option<Option<Bytes>>>,
    completed: bool,
}

impl InFlightLeaderGuard {
    pub(crate) fn complete(mut self, data: Bytes) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.lru.insert(self.key, data.clone());
            if st
                .in_flight
                .get(&self.key)
                .is_some_and(|(g, _)| *g == self.gen_id)
            {
                st.in_flight.remove(&self.key);
            }
        }
        self.completed = true;
        let _ = self.tx.send(Some(Some(data)));
    }
}

impl Drop for InFlightLeaderGuard {
    fn drop(&mut self) {
        if !self.completed {
            {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if st
                    .in_flight
                    .get(&self.key)
                    .is_some_and(|(g, _)| *g == self.gen_id)
                {
                    st.in_flight.remove(&self.key);
                }
            }
            let _ = self.tx.send(Some(None));
        }
    }
}

/// Global byte-capped LRU block cache keyed strictly by `(dialog_id, message_id, block_start)`,
/// with per-block singleflight coalescing for concurrent cold-cache HTTP `Range` requests.
#[derive(Debug, Clone)]
pub struct ServerChunkCache {
    state: Arc<StdMutex<CacheState>>,
}

impl ServerChunkCache {
    /// Creates a cache bounded by `cap_bytes` (`0` disables caching).
    pub fn new(cap_bytes: usize) -> Self {
        Self {
            state: Arc::new(StdMutex::new(CacheState {
                lru: CacheInner::new(cap_bytes),
                in_flight: HashMap::new(),
                next_gen: 1,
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
        if let Some((_, rx)) = st.in_flight.get(&key) {
            return BlockFetchSlot::Waiter(rx.clone());
        }
        let gen_id = st.next_gen;
        st.next_gen = st.next_gen.wrapping_add(1);
        let (tx, rx) = watch::channel(None);
        st.in_flight.insert(key, (gen_id, rx));
        BlockFetchSlot::Leader(InFlightLeaderGuard {
            state: Arc::clone(&self.state),
            key,
            gen_id,
            tx,
            completed: false,
        })
    }

    /// Looks up a cached aligned block for `(dialog_id, message_id, block_start)`.
    pub async fn get(&self, dialog_id: i64, message_id: i32, block_start: u64) -> Option<Bytes> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lru
            .get((dialog_id, message_id, block_start))
    }

    /// Inserts an aligned block, evicting LRU entries if needed to stay within `cap_bytes`.
    pub async fn insert(&self, dialog_id: i64, message_id: i32, block_start: u64, data: Bytes) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lru
            .insert((dialog_id, message_id, block_start), data);
    }

    /// Returns the total cached payload bytes currently retained.
    pub async fn total_bytes(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lru
            .total_bytes
    }

    /// Returns the number of cached blocks currently retained.
    pub async fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lru
            .map
            .len()
    }

    /// Returns `true` when no blocks are cached.
    pub async fn is_empty(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lru
            .map
            .is_empty()
    }
}

type ReaderMap = HashMap<(i64, i32), Arc<ServeMediaRangeReader>>;

/// Shared registry of [`ServeMediaRangeReader`] instances keyed by `(dialog_id, message_id)`.
///
/// Reuses readers across HTTP requests (preserving refreshed `FileLocation` and CDN redirects)
/// with per-reader cache disabled (`cache_cap_bytes = 0`) so memory stays bounded by [`ServerChunkCache`].
#[derive(Debug, Clone, Default)]
pub struct ReaderRegistry {
    readers: Arc<RwLock<ReaderMap>>,
}

impl ReaderRegistry {
    /// Creates an empty reader registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns an existing shared reader for `(entry.dialog_id, entry.message_id)` or creates one.
    pub async fn get_or_open(
        &self,
        entry: &ServeMediaEntry,
        engine: &EngineHandle,
        takeout_id: Option<TakeoutSessionId>,
    ) -> Arc<ServeMediaRangeReader> {
        let key = (entry.dialog_id, entry.message_id);
        if let Some(existing) = self.readers.read().await.get(&key) {
            return Arc::clone(existing);
        }
        let mut guard = self.readers.write().await;
        if let Some(existing) = guard.get(&key) {
            return Arc::clone(existing);
        }
        let reader = Arc::new(engine.open_serve_reader_with_options(entry.clone(), takeout_id, 0));
        guard.insert(key, Arc::clone(&reader));
        reader
    }
}
