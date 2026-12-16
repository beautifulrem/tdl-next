use std::collections::HashMap;
use std::sync::Arc;

use bytes::{Buf, Bytes};
use serde::{Deserialize, Serialize};
use tdl_core::{ChunkAlign, MediaDescriptor, ONE_MIB, validate_download_chunk};
use tdl_protocol::{MAX_DOWNLOAD_CHUNK_SIZE, TakeoutSessionId};

use crate::CancelToken;
use crate::error::EngineError;
use crate::pool::DcPoolCoordinator;
use crate::scheduler::download_common::{
    ChunkEndpointState, ChunkRequest, ChunkRetryCounters, ChunkRetryPolicy, FetchAttempt,
    fetch_chunk_resilient, refresh_file_reference_with_flood_retry,
};
use crate::scheduler::retry::FloodHandler;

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
        let mut out = Vec::new();
        let mut cursor = offset;

        while cursor < target_end {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let block_start = (cursor / SERVE_CHUNK_SIZE as u64) * (SERVE_CHUNK_SIZE as u64);
            let mut block_bytes = self.fetch_aligned_block(block_start, cancel).await?;
            let start = (cursor - block_start) as usize;
            let take = block_bytes
                .len()
                .saturating_sub(start)
                .min((target_end - cursor) as usize);
            if take == 0 {
                return Err(EngineError::Integrity(format!(
                    "short block at offset {cursor}"
                )));
            }
            if cursor == offset {
                let requested = (target_end - offset) as usize;
                if take == requested {
                    block_bytes.advance(start);
                    return Ok(block_bytes.split_to(take));
                }
                out.try_reserve_exact(requested).map_err(|e| {
                    EngineError::InvalidInput(format!("cannot buffer {requested} bytes: {e}"))
                })?;
            }
            out.extend_from_slice(&block_bytes[start..start + take]);
            cursor += take as u64;
        }
        Ok(out.into())
    }

    async fn fetch_aligned_block(
        &self,
        block_start: u64,
        cancel: &CancelToken,
    ) -> Result<Bytes, EngineError> {
        let block_end = block_start
            .saturating_add(SERVE_CHUNK_SIZE as u64)
            .min(self.entry.total_size);
        let policy = ChunkRetryPolicy {
            takeout_id: self.takeout_id,
            max_retries: 5,
            max_flood_retries: MAX_SERVE_FLOOD_RETRIES,
            overwrite_cdn: true,
        };
        let mut flood_handler = FloodHandler::Serve;
        let mut assembled = Vec::new();
        let mut cur = block_start;
        let mut refreshes = 0u32;
        let mut total_expirations = 0u32;
        let mut force_master = false;
        let mut counters = ChunkRetryCounters::default();
        let align_bytes = ChunkAlign::Standard4KiB.bytes();

        while cur < block_end {
            let req = aligned_request_for(cur, block_end, force_master)?;
            match fetch_chunk_resilient(
                &self.pool,
                &self.endpoint,
                req,
                &policy,
                &mut counters,
                &mut flood_handler,
                cancel,
            )
            .await?
            {
                FetchAttempt::Chunk { chunk, used_cdn } => {
                    if chunk.offset != req.offset {
                        return Err(EngineError::Protocol(format!(
                            "chunk offset mismatch: requested {}, got {}",
                            req.offset, chunk.offset
                        )));
                    }
                    // The request starts at or before the cursor on a 4 KiB boundary.
                    let slice_start = (cur - req.offset) as usize;
                    if slice_start >= chunk.bytes.len() {
                        if used_cdn {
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
                    if assembled.is_empty() {
                        if take == remaining {
                            let mut bytes = Bytes::from(chunk.bytes);
                            bytes.advance(slice_start);
                            return Ok(bytes.split_to(take));
                        }
                        assembled.reserve_exact(remaining);
                    }
                    assembled.extend_from_slice(&chunk.bytes[slice_start..slice_start + take]);
                    cur += take as u64;
                    counters = ChunkRetryCounters::default();
                    if used_cdn && !cur.is_multiple_of(align_bytes) {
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

        Ok(assembled.into())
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
        let Some(_guard) = self.endpoint.lock_refresh(attempt_epoch, cancel).await? else {
            return Ok(());
        };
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
        let current_loc = self.endpoint.location().await;
        let chosen =
            crate::scheduler::select_matching_media(&refreshed, &current_loc).ok_or_else(|| {
                EngineError::NotFound("refreshed origin returned no matching media".into())
            })?;
        if current_loc.payload_id() != chosen.location.payload_id()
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

fn aligned_request_for(
    cur: u64,
    block_end: u64,
    force_master: bool,
) -> Result<ChunkRequest, EngineError> {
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
    Ok(ChunkRequest {
        force_master,
        ..validate_download_chunk(req_off, limit as i32, false)?.into()
    })
}
