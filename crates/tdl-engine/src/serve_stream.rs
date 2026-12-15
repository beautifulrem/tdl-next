use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tdl_core::{ChunkAlign, MediaDescriptor, ONE_MIB, validate_download_chunk};
use tdl_protocol::{MAX_DOWNLOAD_CHUNK_SIZE, TakeoutSessionId};

use crate::CancelToken;
use crate::error::EngineError;
use crate::pool::DcPoolCoordinator;
use crate::scheduler::download_common::{
    ChunkEndpointState, ChunkRequest, ChunkRetryCounters, ChunkRetryPolicy, FetchAttempt,
    FloodHandler, fetch_chunk_resilient, refresh_file_reference_with_flood_retry,
};
use crate::scheduler::same_download_payload;

const SERVE_CHUNK_SIZE: i32 = MAX_DOWNLOAD_CHUNK_SIZE; // 512 KiB
const MAX_SERVE_FLOOD_RETRIES: u32 = 5;

/// Explicit allowlist entry exposed by `tdl-engine` for `tdl-serve` (eliminating IDOR).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeMediaEntry {
    pub dialog_id: i64,
    pub message_id: i32,
    pub file_name: String,
    pub mime_type: String,
    pub total_size: u64,
    /// Unix modification time of the media itself, if known. An original
    /// message timestamp is unsuitable for HTTP conditional requests.
    pub mtime: Option<i64>,
    pub media: MediaDescriptor,
}

/// Allowlist of `(dialog_id, message_id)` entries authorized for HTTP serve, fixed at creation.
#[derive(Debug, Clone, Default)]
pub struct ServeAllowlist {
    entries: Arc<HashMap<(i64, i32), ServeMediaEntry>>,
}

impl ServeAllowlist {
    /// Creates an allowlist of `items`.
    pub fn new(items: impl IntoIterator<Item = ServeMediaEntry>) -> Self {
        let map = items
            .into_iter()
            .map(|item| ((item.dialog_id, item.message_id), item))
            .collect();
        Self {
            entries: Arc::new(map),
        }
    }

    /// Looks up `(dialog_id, message_id)`; returns `None` if not explicitly allowlisted.
    pub fn get(&self, dialog_id: i64, message_id: i32) -> Option<ServeMediaEntry> {
        self.entries.get(&(dialog_id, message_id)).cloned()
    }

    /// Lists all authorized entries sorted deterministically by `(dialog_id, message_id)`.
    pub fn list(&self) -> Vec<ServeMediaEntry> {
        let mut out: Vec<ServeMediaEntry> = self.entries.values().cloned().collect();
        out.sort_by_key(|e| (e.dialog_id, e.message_id));
        out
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
    endpoint: Arc<ChunkEndpointState>,
    takeout_id: Option<TakeoutSessionId>,
    shutdown: CancelToken,
}

impl ServeMediaRangeReader {
    /// Creates a range reader for `entry`, reading through the `takeout_id` session if given.
    pub(crate) fn new(
        entry: ServeMediaEntry,
        pool: Arc<DcPoolCoordinator>,
        takeout_id: Option<TakeoutSessionId>,
        shutdown: CancelToken,
    ) -> Self {
        let endpoint = Arc::new(ChunkEndpointState::new(entry.media.location.clone()));
        Self {
            entry,
            pool,
            endpoint,
            takeout_id,
            shutdown,
        }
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
        tokio::select! {
            biased;
            () = self.shutdown.cancelled() => Err(EngineError::Canceled),
            result = self.read_range_inner(offset, len, cancel) => result,
        }
    }

    async fn read_range_inner(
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
            let block_bytes = self.fetch_aligned_block(block_start, cancel).await?;
            if block_bytes.is_empty() {
                break;
            }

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

    fn block_retry_policy(&self) -> ChunkRetryPolicy<'_> {
        ChunkRetryPolicy {
            takeout_id: self.takeout_id,
            max_retries: 5,
            max_flood_retries: MAX_SERVE_FLOOD_RETRIES,
            overwrite_cdn: true,
            notify_migrate: false,
            probe_settled: None,
        }
    }

    async fn fetch_aligned_block(
        &self,
        block_start: u64,
        cancel: &CancelToken,
    ) -> Result<Bytes, EngineError> {
        let block_end = block_start
            .saturating_add(SERVE_CHUNK_SIZE as u64)
            .min(self.entry.total_size);
        let policy = self.block_retry_policy();
        let mut flood_handler = FloodHandler::Serve;
        let mut assembled: Option<Vec<u8>> = None;
        let mut cur = block_start;
        let mut refreshes = 0u32;
        let mut total_expirations = 0u32;
        let mut force_master = false;
        let mut counters = ChunkRetryCounters::default();
        let align_bytes = ChunkAlign::Standard4KiB.bytes();

        while cur < block_end {
            let (req_off, req_lim) = aligned_request_for(cur, block_end)?;
            match fetch_chunk_resilient(
                &self.pool,
                &self.endpoint,
                ChunkRequest {
                    offset: req_off,
                    limit: req_lim,
                    precise: false,
                    force_master,
                },
                &policy,
                &mut counters,
                &mut flood_handler,
                cancel,
            )
            .await?
            {
                FetchAttempt::Chunk { chunk, used_cdn } => {
                    if chunk.offset != req_off {
                        return Err(EngineError::Protocol(format!(
                            "chunk offset mismatch: requested {req_off}, got {}",
                            chunk.offset
                        )));
                    }
                    let chunk_end = chunk.offset.saturating_add(chunk.bytes.len() as u64);
                    let slice_start = cur.saturating_sub(chunk.offset) as usize;
                    if chunk.bytes.is_empty()
                        || cur < chunk.offset
                        || slice_start >= chunk.bytes.len()
                        || chunk_end <= cur
                    {
                        if used_cdn && !force_master {
                            force_master = true;
                            continue;
                        }
                        return Err(EngineError::Integrity(format!(
                            "truncated or empty chunk at offset {cur} (chunk_offset={}, len={}, block_end={block_end}, total_size={})",
                            chunk.offset,
                            chunk.bytes.len(),
                            self.entry.total_size
                        )));
                    }
                    let remaining = (block_end - cur) as usize;
                    let take = remaining.min(chunk.bytes.len() - slice_start);
                    if assembled.is_none() && take == remaining {
                        return Ok(if slice_start == 0 && take == chunk.bytes.len() {
                            Bytes::from(chunk.bytes)
                        } else {
                            Bytes::from(chunk.bytes).slice(slice_start..slice_start + take)
                        });
                    }
                    let buf = assembled.get_or_insert_with(|| {
                        Vec::with_capacity((block_end - block_start) as usize)
                    });
                    buf.extend_from_slice(&chunk.bytes[slice_start..slice_start + take]);
                    cur += take as u64;
                    counters = ChunkRetryCounters::default();
                    if cur < block_end
                        && used_cdn
                        && !force_master
                        && !cur.is_multiple_of(align_bytes)
                    {
                        force_master = true;
                    }
                }
                FetchAttempt::FileMigrated => {}
                FetchAttempt::FileReferenceExpired { attempt_epoch } => {
                    self.refresh_serve_file_ref(
                        attempt_epoch,
                        &mut refreshes,
                        &mut total_expirations,
                        cancel,
                    )
                    .await?;
                }
            }
        }

        Ok(assembled.map_or_else(Bytes::new, Bytes::from))
    }

    async fn refresh_serve_file_ref(
        &self,
        attempt_epoch: u64,
        refreshes: &mut u32,
        total_expirations: &mut u32,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        *total_expirations += 1;
        if *total_expirations > 12 {
            return Err(EngineError::Protocol(
                "file reference expired repeatedly during serve stream".into(),
            ));
        }
        let _rl = self.endpoint.lock_refresh(cancel).await?;
        if self.endpoint.refresh_epoch.load(Ordering::Acquire) != attempt_epoch {
            return Ok(());
        }
        *refreshes += 1;
        if *refreshes > 3 {
            return Err(EngineError::Protocol(
                "file reference expired during serve stream".into(),
            ));
        }
        let mut flood_handler = FloodHandler::Serve;
        let refreshed = refresh_file_reference_with_flood_retry(
            &self.pool,
            &self.entry.media.origin,
            MAX_SERVE_FLOOD_RETRIES,
            &mut flood_handler,
            cancel,
        )
        .await?;
        let current_loc = self.endpoint.location.read().await.clone();
        let chosen =
            crate::scheduler::select_matching_media(&refreshed, &current_loc).ok_or_else(|| {
                EngineError::NotFound("refreshed origin returned no matching media".into())
            })?;
        if !same_download_payload(&current_loc, &chosen.location)
            || chosen.size.is_some_and(|sz| sz != self.entry.total_size)
        {
            return Err(EngineError::Integrity(
                "refreshed media payload or size changed during serve stream".into(),
            ));
        }
        self.endpoint
            .apply_refreshed_location(chosen.location)
            .await;
        Ok(())
    }
}

fn aligned_request_for(cur: u64, block_end: u64) -> Result<(u64, i32), EngineError> {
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
    let limit_i32 = limit as i32;
    validate_download_chunk(req_off, limit_i32, false)?;
    Ok((req_off, limit_i32))
}
