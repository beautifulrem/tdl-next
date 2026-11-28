use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tdl_core::{ChunkAlign, MediaDescriptor, ONE_MIB, validate_download_chunk};
use tdl_protocol::{
    CdnRedirectInfo, FileLocation, MAX_DOWNLOAD_CHUNK_SIZE, MediaLanePurpose, ProtocolError,
    TakeoutSessionId,
};
use tokio::sync::{Mutex, RwLock};

use crate::cancel::CancelToken;
use crate::error::EngineError;
use crate::pool::DcPoolCoordinator;

const SERVE_CHUNK_SIZE: i32 = MAX_DOWNLOAD_CHUNK_SIZE; // 512 KiB
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024; // 16 MiB bounded FIFO/LRU cache

/// Explicit allowlist entry exposed by `tdl-engine` for `tdl-serve` (eliminating IDOR).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeMediaEntry {
    pub dialog_id: i64,
    pub message_id: i32,
    pub file_name: String,
    pub mime_type: String,
    pub total_size: u64,
    pub mtime: Option<i64>,
    pub media: MediaDescriptor,
}

/// Thread-safe allowlist of `(dialog_id, message_id)` entries authorized for HTTP serve.
#[derive(Debug, Clone, Default)]
pub struct ServeAllowlist {
    entries: Arc<RwLock<HashMap<(i64, i32), ServeMediaEntry>>>,
}

impl ServeAllowlist {
    /// Creates an allowlist seeded with `items`.
    pub fn new(items: impl IntoIterator<Item = ServeMediaEntry>) -> Self {
        let mut map = HashMap::new();
        for item in items {
            map.insert((item.dialog_id, item.message_id), item);
        }
        Self {
            entries: Arc::new(RwLock::new(map)),
        }
    }

    /// Inserts or updates an authorized entry.
    pub async fn insert(&self, entry: ServeMediaEntry) {
        self.entries
            .write()
            .await
            .insert((entry.dialog_id, entry.message_id), entry);
    }

    /// Looks up `(dialog_id, message_id)`; returns `None` if not explicitly allowlisted.
    pub async fn get(&self, dialog_id: i64, message_id: i32) -> Option<ServeMediaEntry> {
        self.entries
            .read()
            .await
            .get(&(dialog_id, message_id))
            .cloned()
    }

    /// Lists all authorized entries sorted deterministically by `(dialog_id, message_id)`.
    pub async fn list(&self) -> Vec<ServeMediaEntry> {
        let guard = self.entries.read().await;
        let mut out: Vec<ServeMediaEntry> = guard.values().cloned().collect();
        out.sort_by_key(|e| (e.dialog_id, e.message_id));
        out
    }
}

#[derive(Debug, Default)]
struct BoundedChunkCache {
    map: HashMap<u64, Bytes>,
    order: VecDeque<u64>,
    total_bytes: usize,
    cap_bytes: usize,
}

impl BoundedChunkCache {
    fn new(cap_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            cap_bytes,
        }
    }

    fn get(&mut self, offset: u64) -> Option<Bytes> {
        let val = self.map.get(&offset).cloned()?;
        self.order.retain(|&k| k != offset);
        self.order.push_back(offset);
        Some(val)
    }

    fn insert(&mut self, offset: u64, data: Bytes) {
        if data.is_empty() || data.len() > self.cap_bytes {
            return;
        }
        if let Some(old) = self.map.remove(&offset) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
            self.order.retain(|&k| k != offset);
        }
        while self.total_bytes + data.len() > self.cap_bytes {
            let Some(evict_key) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.map.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.len());
            }
        }
        self.total_bytes += data.len();
        self.order.push_back(offset);
        self.map.insert(offset, data);
    }
}

/// Bounded byte-range reader over `MediaPool` for `tdl-serve`.
///
/// Translates arbitrary HTTP `Range` offsets into protocol-compliant 4 KiB / 1 MiB
/// `upload.getFile` / `upload.getCdnFile` requests without buffering whole files in RAM.
#[derive(Debug, Clone)]
pub struct ServeMediaRangeReader {
    entry: ServeMediaEntry,
    pool: Arc<DcPoolCoordinator>,
    location: Arc<RwLock<FileLocation>>,
    cdn_redirect: Arc<RwLock<Option<CdnRedirectInfo>>>,
    cache: Arc<Mutex<BoundedChunkCache>>,
    cache_cap_bytes: usize,
    refresh_lock: Arc<Mutex<()>>,
    refresh_epoch: Arc<AtomicU64>,
    takeout_id: Option<TakeoutSessionId>,
}

impl ServeMediaRangeReader {
    /// Creates a new bounded range reader for `entry` with the default 16 MiB cache and no takeout session.
    pub fn new(entry: ServeMediaEntry, pool: Arc<DcPoolCoordinator>) -> Self {
        Self::with_options(entry, pool, None, MAX_CACHE_BYTES)
    }

    /// Creates a bounded range reader with explicit `takeout_id` and per-reader `cache_cap_bytes`.
    pub fn with_options(
        entry: ServeMediaEntry,
        pool: Arc<DcPoolCoordinator>,
        takeout_id: Option<TakeoutSessionId>,
        cache_cap_bytes: usize,
    ) -> Self {
        let loc = entry.media.location.clone();
        Self {
            entry,
            pool,
            location: Arc::new(RwLock::new(loc)),
            cdn_redirect: Arc::new(RwLock::new(None)),
            cache: Arc::new(Mutex::new(BoundedChunkCache::new(cache_cap_bytes))),
            cache_cap_bytes,
            refresh_lock: Arc::new(Mutex::new(())),
            refresh_epoch: Arc::new(AtomicU64::new(0)),
            takeout_id,
        }
    }

    /// Returns the configured [`TakeoutSessionId`], if any.
    pub fn takeout_id(&self) -> Option<TakeoutSessionId> {
        self.takeout_id
    }

    /// Returns the underlying allowlisted metadata entry.
    pub fn entry(&self) -> &ServeMediaEntry {
        &self.entry
    }

    /// Returns the expected total file size in bytes.
    pub fn total_size(&self) -> u64 {
        self.entry.total_size
    }

    /// Reads up to `len` bytes starting at `offset` (`[offset, min(offset + len, total_size))`).
    pub async fn read_range(
        &self,
        offset: u64,
        len: usize,
        cancel: &CancelToken,
    ) -> Result<Bytes, EngineError> {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        if len == 0 || offset >= self.entry.total_size {
            return Ok(Bytes::new());
        }

        let target_end = offset.saturating_add(len as u64).min(self.entry.total_size);
        let mut out: Option<Vec<u8>> = None;
        let mut cursor = offset;

        while cursor < target_end {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let block_start = (cursor / SERVE_CHUNK_SIZE as u64) * (SERVE_CHUNK_SIZE as u64);
            let block_bytes = if self.cache_cap_bytes == 0 {
                let fetched = self.fetch_aligned_block(block_start, cancel).await?;
                if fetched.is_empty() {
                    break;
                }
                fetched
            } else if let Some(cached) = self.cache.lock().await.get(block_start) {
                cached
            } else {
                let fetched = self.fetch_aligned_block(block_start, cancel).await?;
                if fetched.is_empty() {
                    break;
                }
                self.cache.lock().await.insert(block_start, fetched.clone());
                fetched
            };

            let rel_start = (cursor - block_start) as usize;
            if rel_start >= block_bytes.len() {
                break;
            }
            let avail = block_bytes.len() - rel_start;
            let take = avail.min((target_end - cursor) as usize);
            if out.is_none() && cursor + take as u64 >= target_end {
                return Ok(if rel_start == 0 && take == block_bytes.len() {
                    block_bytes
                } else {
                    block_bytes.slice(rel_start..rel_start + take)
                });
            }
            let buf = out.get_or_insert_with(|| Vec::with_capacity((target_end - offset) as usize));
            buf.extend_from_slice(&block_bytes[rel_start..rel_start + take]);
            cursor += take as u64;
        }

        Ok(out.map_or_else(Bytes::new, Bytes::from))
    }

    async fn fetch_aligned_block(
        &self,
        block_start: u64,
        cancel: &CancelToken,
    ) -> Result<Bytes, EngineError> {
        let block_end = block_start
            .saturating_add(SERVE_CHUNK_SIZE as u64)
            .min(self.entry.total_size);
        let mut assembled: Option<Vec<u8>> = None;
        let mut cur = block_start;
        let mut refreshes = 0u32;
        let mut total_expirations = 0u32;
        let mut retries = 0u32;
        let mut flood_retries = 0u32;
        const MAX_SERVE_FLOOD_RETRIES: u32 = 5;
        let mut force_master = false;
        let align_bytes = ChunkAlign::Standard4KiB.bytes();

        while cur < block_end {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let (req_off, req_lim, precise) = aligned_request_for(cur, block_end)?;
            let attempt_epoch = self.refresh_epoch.load(Ordering::Acquire);
            let loc = self.location.read().await.clone();
            let redirect_opt = if force_master {
                None
            } else {
                self.cdn_redirect.read().await.clone()
            };
            let dc_id = loc.dc_id();
            let effective_dc = redirect_opt.as_ref().map_or(dc_id, |r| r.dc_id);

            let res = if let Some(ref redirect) = redirect_opt {
                self.pool
                    .cooldowns()
                    .wait_dc_ready(redirect.dc_id, None, cancel, self.pool.bus())
                    .await?;
                tokio::select! {
                    r = self.pool.media_pool().get_cdn_file_chunk(
                        redirect,
                        dc_id,
                        req_off,
                        req_lim,
                        precise,
                    ) => r,
                    () = cancel.cancelled() => return Err(EngineError::Canceled),
                }
            } else {
                match self
                    .pool
                    .acquire_media_lane_proto(dc_id, MediaLanePurpose::Download, None, cancel)
                    .await?
                {
                    Ok(lease) => {
                        tokio::select! {
                            r = self.pool.media_pool().get_file_chunk(
                                &lease,
                                &loc,
                                req_off,
                                req_lim,
                                precise,
                                !force_master,
                                self.takeout_id,
                            ) => r,
                            () = cancel.cancelled() => return Err(EngineError::Canceled),
                        }
                    }
                    Err(proto_err) => Err(proto_err),
                }
            };

            match res {
                Ok(chunk) => {
                    retries = 0;
                    flood_retries = 0;
                    if chunk.bytes.is_empty() {
                        if redirect_opt.is_some() && !force_master {
                            force_master = true;
                            continue;
                        }
                        return Err(EngineError::Integrity(format!(
                            "unexpected premature empty chunk at offset {cur} (block_end={block_end}, total_size={})",
                            self.entry.total_size
                        )));
                    }
                    let chunk_end = chunk.offset.saturating_add(chunk.bytes.len() as u64);
                    let slice_start = cur.saturating_sub(chunk.offset) as usize;
                    if cur < chunk.offset || slice_start >= chunk.bytes.len() || chunk_end <= cur {
                        if redirect_opt.is_some() && !force_master {
                            force_master = true;
                            continue;
                        }
                        return Err(EngineError::Integrity(format!(
                            "truncated chunk at offset {cur} (chunk_offset={}, len={}, block_end={block_end}, total_size={})",
                            chunk.offset,
                            chunk.bytes.len(),
                            self.entry.total_size
                        )));
                    }
                    let remaining = (block_end - cur) as usize;
                    let available = chunk.bytes.len() - slice_start;
                    let take = remaining.min(available);
                    if assembled.is_none() && take == remaining {
                        if slice_start == 0 && take == chunk.bytes.len() {
                            return Ok(Bytes::from(chunk.bytes));
                        }
                        return Ok(Bytes::from(chunk.bytes).slice(slice_start..slice_start + take));
                    }
                    let buf = assembled.get_or_insert_with(|| {
                        Vec::with_capacity((block_end - block_start) as usize)
                    });
                    buf.extend_from_slice(&chunk.bytes[slice_start..slice_start + take]);
                    cur += take as u64;
                    if cur < block_end
                        && redirect_opt.is_some()
                        && !force_master
                        && !cur.is_multiple_of(align_bytes)
                    {
                        force_master = true;
                    }
                }
                Err(ProtocolError::CdnRedirect(redirect)) => {
                    *self.cdn_redirect.write().await = Some(*redirect);
                }
                Err(ProtocolError::FileMigrate { dc_id: target_dc }) => {
                    let mut guard = self.location.write().await;
                    *guard = guard.with_dc_id(target_dc);
                }
                Err(ProtocolError::FileReferenceExpired) => {
                    total_expirations += 1;
                    if total_expirations > 12 {
                        return Err(EngineError::Protocol(
                            "file reference expired repeatedly during serve stream".into(),
                        ));
                    }
                    let _rl = self.refresh_lock.lock().await;
                    if self.refresh_epoch.load(Ordering::Acquire) == attempt_epoch {
                        refreshes += 1;
                        if refreshes > 3 {
                            return Err(EngineError::Protocol(
                                "file reference expired during serve stream".into(),
                            ));
                        }
                        let home_dc = self.pool.backend().home_dc();
                        let mut refresh_floods = 0u32;
                        let refreshed = loop {
                            if cancel.is_cancelled() {
                                return Err(EngineError::Canceled);
                            }
                            self.pool
                                .cooldowns()
                                .wait_dc_ready(home_dc, None, cancel, self.pool.bus())
                                .await?;
                            let res = tokio::select! {
                                r = self.pool.backend().refresh_file_reference(&self.entry.media.origin) => r,
                                () = cancel.cancelled() => return Err(EngineError::Canceled),
                            };
                            match res {
                                Ok(items) => break items,
                                Err(ProtocolError::DcFloodWait {
                                    dc_id: flood_dc,
                                    seconds,
                                    premium,
                                }) => {
                                    refresh_floods += 1;
                                    if refresh_floods > MAX_SERVE_FLOOD_RETRIES {
                                        return Err(EngineError::RateLimited { seconds, premium });
                                    }
                                    self.pool
                                        .cooldowns()
                                        .record_dc_flood(flood_dc, seconds, premium);
                                    self.pool
                                        .cooldowns()
                                        .wait_dc_ready(flood_dc, None, cancel, self.pool.bus())
                                        .await?;
                                }
                                Err(ProtocolError::FloodWait { seconds, premium }) => {
                                    refresh_floods += 1;
                                    if refresh_floods > MAX_SERVE_FLOOD_RETRIES {
                                        return Err(EngineError::RateLimited { seconds, premium });
                                    }
                                    self.pool
                                        .cooldowns()
                                        .record_dc_flood(home_dc, seconds, premium);
                                    self.pool
                                        .cooldowns()
                                        .wait_dc_ready(home_dc, None, cancel, self.pool.bus())
                                        .await?;
                                }
                                Err(other) => return Err(EngineError::from(other)),
                            }
                        };
                        let current_loc = self.location.read().await.clone();
                        let chosen =
                            crate::scheduler::select_matching_media(&refreshed, &current_loc)
                                .ok_or_else(|| {
                                    EngineError::NotFound(
                                        "refreshed origin returned no matching media".into(),
                                    )
                                })?;
                        if chosen.size.is_some_and(|sz| sz != self.entry.total_size) {
                            return Err(EngineError::Integrity(
                                "refreshed media size changed during serve stream".into(),
                            ));
                        }
                        *self.location.write().await = chosen.location;
                        *self.cdn_redirect.write().await = None;
                        self.refresh_epoch.fetch_add(1, Ordering::Release);
                    }
                }
                Err(ProtocolError::DcFloodWait {
                    dc_id: flood_dc,
                    seconds,
                    premium,
                }) => {
                    flood_retries += 1;
                    if flood_retries > MAX_SERVE_FLOOD_RETRIES {
                        return Err(EngineError::RateLimited { seconds, premium });
                    }
                    self.pool
                        .cooldowns()
                        .record_dc_flood(flood_dc, seconds, premium);
                    self.pool
                        .cooldowns()
                        .wait_dc_ready(flood_dc, None, cancel, self.pool.bus())
                        .await?;
                }
                Err(ProtocolError::FloodWait { seconds, premium }) => {
                    flood_retries += 1;
                    if flood_retries > MAX_SERVE_FLOOD_RETRIES {
                        return Err(EngineError::RateLimited { seconds, premium });
                    }
                    self.pool
                        .cooldowns()
                        .record_dc_flood(effective_dc, seconds, premium);
                    self.pool
                        .cooldowns()
                        .wait_dc_ready(effective_dc, None, cancel, self.pool.bus())
                        .await?;
                }
                Err(ProtocolError::TransientDisconnect(msg)) => {
                    retries += 1;
                    if retries > 5 {
                        return Err(EngineError::Protocol(msg));
                    }
                    let backoff = Duration::from_millis((50u64 << (retries - 1).min(5)).min(2000));
                    tokio::select! {
                        () = tokio::time::sleep(backoff) => {}
                        () = cancel.cancelled() => return Err(EngineError::Canceled),
                    }
                }
                Err(other) => return Err(EngineError::from(other)),
            }
        }

        Ok(assembled.map_or_else(Bytes::new, Bytes::from))
    }
}

fn aligned_request_for(cur: u64, block_end: u64) -> Result<(u64, i32, bool), EngineError> {
    let align_unit = ChunkAlign::Standard4KiB.bytes();
    let req_off = (cur / align_unit) * align_unit;
    let remaining_from_off = block_end.saturating_sub(req_off);
    let max_in_mib = ONE_MIB - (req_off % ONE_MIB);

    let mut limit = MAX_DOWNLOAD_CHUNK_SIZE as u64;
    while limit > align_unit
        && (limit > max_in_mib || !req_off.is_multiple_of(limit) || limit / 2 >= remaining_from_off)
    {
        limit /= 2;
    }
    if limit > max_in_mib {
        limit = align_unit;
    }
    let limit_i32 = limit as i32;
    validate_download_chunk(req_off, limit_i32, false)?;
    Ok((req_off, limit_i32, false))
}
