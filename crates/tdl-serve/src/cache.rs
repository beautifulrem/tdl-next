use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use bytes::Bytes;
use tdl_engine::{EngineHandle, ServeMediaEntry, ServeMediaRangeReader};
use tdl_protocol::TakeoutSessionId;
use tokio::sync::{Mutex, RwLock};

#[derive(Debug, Default)]
struct CacheInner {
    map: HashMap<(i64, i32, u64), Bytes>,
    order: VecDeque<(i64, i32, u64)>,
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

    fn get(&mut self, key: (i64, i32, u64)) -> Option<Bytes> {
        let val = self.map.get(&key).cloned()?;
        self.order.retain(|&k| k != key);
        self.order.push_back(key);
        Some(val)
    }

    fn insert(&mut self, key: (i64, i32, u64), data: Bytes) {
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

/// Global byte-capped LRU block cache keyed strictly by `(dialog_id, message_id, block_start)`.
#[derive(Debug, Clone)]
pub struct ServerChunkCache {
    inner: Arc<Mutex<CacheInner>>,
}

impl ServerChunkCache {
    /// Creates a cache bounded by `cap_bytes` (`0` disables caching).
    pub fn new(cap_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(CacheInner::new(cap_bytes))),
        }
    }

    /// Looks up a cached aligned block for `(dialog_id, message_id, block_start)`.
    pub async fn get(&self, dialog_id: i64, message_id: i32, block_start: u64) -> Option<Bytes> {
        self.inner
            .lock()
            .await
            .get((dialog_id, message_id, block_start))
    }

    /// Inserts an aligned block, evicting LRU entries if needed to stay within `cap_bytes`.
    pub async fn insert(&self, dialog_id: i64, message_id: i32, block_start: u64, data: Bytes) {
        self.inner
            .lock()
            .await
            .insert((dialog_id, message_id, block_start), data);
    }

    /// Returns the total cached payload bytes currently retained.
    pub async fn total_bytes(&self) -> usize {
        self.inner.lock().await.total_bytes
    }

    /// Returns the number of cached blocks currently retained.
    pub async fn len(&self) -> usize {
        self.inner.lock().await.map.len()
    }

    /// Returns `true` when no blocks are cached.
    pub async fn is_empty(&self) -> bool {
        self.inner.lock().await.map.is_empty()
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
