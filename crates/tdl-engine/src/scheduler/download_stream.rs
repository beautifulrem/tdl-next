use std::time::Instant;

use bytes::Bytes;
use tdl_core::{ChunkBitmap, TransferKind, TransferState, TransferTask};

use super::download_common::{
    ChunkEndpointState, ChunkRequest, ChunkRetryCounters, ChunkRetryPolicy, FetchAttempt,
    fetch_chunk_resilient, refresh_file_reference_with_flood_retry,
};
use super::resume::{clamp_unknown_size_limit, select_matching_media};
use super::{KernelDownloadRequest, StagedDownload, TransferKernel};
use crate::CancelToken;
use crate::disk::{BoundedDiskWriter, StagingPaths};
use crate::error::EngineError;
use crate::events::{StreamPayload, TaskProgressSnapshot};
use crate::scheduler::retry::FloodHandler;

struct StreamState {
    payload: StreamPayload,
    offset: u64,
    chunks_done: u64,
    mtime: Option<i32>,
    refreshes: u32,
    force_master: bool,
    counters: ChunkRetryCounters,
    started_at: Instant,
}

impl StreamState {
    fn snapshot(&self, task: &TransferTask, state: TransferState) -> TaskProgressSnapshot {
        let completed = state == TransferState::Completed;
        let total_bytes = if completed {
            self.offset
        } else {
            task.media.as_ref().and_then(|m| m.size).unwrap_or_default()
        };
        let (bytes_per_sec, eta_seconds) = super::rate_and_eta(
            self.offset,
            0,
            total_bytes,
            self.started_at.elapsed().as_secs_f64(),
        );
        TaskProgressSnapshot {
            task_id: task.id,
            namespace: task.namespace.clone(),
            kind: TransferKind::Download,
            state,
            bytes_done: self.offset,
            total_bytes,
            chunks_done: self.chunks_done,
            total_chunks: self.chunks_done,
            bytes_per_sec,
            eta_seconds,
            active_workers: usize::from(!completed),
            target_workers: 1,
            updated_at_ms: tdl_core::now_unix_ms(),
        }
    }

    fn new(initial_refreshes: u32, location: &tdl_protocol::FileLocation) -> Self {
        Self {
            payload: StreamPayload::new(location),
            offset: 0,
            chunks_done: 0,
            mtime: None,
            refreshes: initial_refreshes,
            force_master: false,
            counters: ChunkRetryCounters::default(),
            started_at: Instant::now(),
        }
    }

    fn check_chunk(
        &mut self,
        chunk: &tdl_protocol::DownloadChunk,
        req_limit: i32,
        used_cdn: bool,
        expected_size: Option<u64>,
    ) -> Result<Option<(u64, bool)>, EngineError> {
        if chunk.mtime > 0 && self.mtime.is_none() {
            self.mtime = Some(chunk.mtime);
        }
        let got_len = chunk.bytes.len();
        if got_len > req_limit as usize {
            return Err(EngineError::Protocol(format!(
                "stream chunk length {got_len} exceeds requested limit {req_limit}"
            )));
        }
        if chunk.offset != self.offset {
            return Err(EngineError::Protocol(format!(
                "unexpected stream chunk offset {} (expected {})",
                chunk.offset, self.offset
            )));
        }
        let next_offset = self.offset.saturating_add(got_len as u64);
        if got_len > 0
            && used_cdn
            && got_len < req_limit as usize
            && !next_offset.is_multiple_of(4096)
        {
            // A short unaligned CDN chunk may be mid-file truncation rather than
            // EOF; re-fetch this aligned offset from the master DC to verify.
            self.force_master = true;
            return Ok(None);
        }
        let eof = got_len == 0 || (got_len < req_limit as usize && !used_cdn);
        if let Some(expected) = expected_size
            && (next_offset > expected || (eof && next_offset != expected))
        {
            return Err(EngineError::Integrity(format!(
                "stream reached {next_offset} bytes, expected {expected} after file reference refresh"
            )));
        }

        Ok(Some((next_offset, eof)))
    }

    fn reset_payload(&mut self, location: &tdl_protocol::FileLocation) {
        self.payload = StreamPayload::new(location);
        self.offset = 0;
        self.chunks_done = 0;
        self.mtime = None;
        self.force_master = false;
        self.counters = ChunkRetryCounters::default();
    }
}

impl TransferKernel {
    pub(super) async fn run_unknown_size_download(
        &self,
        req: &KernelDownloadRequest,
        task: &mut TransferTask,
        paths: &StagingPaths,
        initial_refreshes: u32,
        cancel: &CancelToken,
    ) -> Result<StagedDownload, EngineError> {
        let mut writer_opt =
            Some(BoundedDiskWriter::open(paths.clone(), 0, false, &self.config.disk).await?);
        let res = self
            .run_unknown_size_download_inner(req, task, &mut writer_opt, initial_refreshes, cancel)
            .await;
        if let Some(w) = writer_opt {
            w.close().await;
        }
        res
    }

    async fn run_unknown_size_download_inner(
        &self,
        req: &KernelDownloadRequest,
        task: &mut TransferTask,
        writer_opt: &mut Option<BoundedDiskWriter>,
        initial_refreshes: u32,
        cancel: &CancelToken,
    ) -> Result<StagedDownload, EngineError> {
        let endpoint = ChunkEndpointState::new(req.media.location.clone());
        let policy = ChunkRetryPolicy {
            takeout_id: req.takeout.as_ref().map(|t| t.id()),
            max_retries: self.config.max_chunk_retries,
            max_flood_retries: self.config.max_flood_retries(),
            overwrite_cdn: true,
        };
        let part_size = self.config.app.part_size;
        let mut state = StreamState::new(initial_refreshes, &req.media.location);

        loop {
            let req_limit = clamp_unknown_size_limit(state.offset, part_size)?;
            let mut flood_handler = FloodHandler::Task { kernel: self, task };
            match fetch_chunk_resilient(
                &self.pool,
                &endpoint,
                ChunkRequest {
                    offset: state.offset,
                    limit: req_limit,
                    precise: false,
                    force_master: state.force_master,
                },
                &policy,
                &mut state.counters,
                &mut flood_handler,
                cancel,
            )
            .await?
            {
                FetchAttempt::Chunk { chunk, used_cdn } => {
                    let Some((next_offset, eof)) = state.check_chunk(
                        &chunk,
                        req_limit,
                        used_cdn,
                        task.media.as_ref().and_then(|media| media.size),
                    )?
                    else {
                        continue;
                    };
                    if !chunk.bytes.is_empty() {
                        let writer = writer_opt
                            .as_ref()
                            .ok_or_else(|| EngineError::Io("disk writer closed".into()))?;
                        writer
                            .write_chunk(state.offset, Bytes::from(chunk.bytes))
                            .await?;
                        state.offset = next_offset;
                        state.counters = ChunkRetryCounters::default();
                        state.chunks_done += 1;
                        self.emit_stream_progress(task, &state, false);
                    }
                    if eof {
                        return self
                            .finalize_unknown_size_download(task, writer_opt, &state)
                            .await;
                    }
                }
                FetchAttempt::FileMigrated => {
                    if let Some(media) = task.media.as_mut() {
                        media.location = endpoint.location().await;
                        self.storage
                            .update_task_media(task.id, media, 0, None, tdl_core::now_unix_ms())
                            .await?;
                    }
                }
                FetchAttempt::FileReferenceExpired { .. } => {
                    self.refresh_stream_file_ref(
                        &req.media.origin,
                        task,
                        &endpoint,
                        writer_opt.as_ref(),
                        &mut state,
                        cancel,
                    )
                    .await?;
                }
            }
        }
    }

    async fn refresh_stream_file_ref(
        &self,
        origin: &tdl_core::OriginRef,
        task: &mut TransferTask,
        endpoint: &ChunkEndpointState,
        writer: Option<&BoundedDiskWriter>,
        state: &mut StreamState,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        state.refreshes += 1;
        if state.refreshes > self.config.max_file_ref_refreshes {
            return Err(EngineError::Protocol(
                "file reference expired too many times".into(),
            ));
        }
        let max_flood_retries = self.config.max_flood_retries();
        let mut flood_handler = FloodHandler::Task { kernel: self, task };
        let refreshed = refresh_file_reference_with_flood_retry(
            &self.pool,
            origin,
            max_flood_retries,
            &mut flood_handler,
            cancel,
        )
        .await?;
        let cur_loc = endpoint.location().await;
        let chosen = select_matching_media(&refreshed, &cur_loc).ok_or_else(|| {
            EngineError::NotFound("refreshed origin returned no matching media".into())
        })?;
        let payload_changed = cur_loc.payload_id() != chosen.location.payload_id();
        let previous_size = task.media.as_ref().and_then(|m| m.size);
        if let Some(media) = task.media.as_mut() {
            // A later refresh can omit the size; retain it only for the same payload.
            if payload_changed || chosen.size.is_some() {
                media.size = chosen.size;
            }
            media.location = chosen.location.clone();
            self.storage
                .update_task_media(task.id, media, 0, None, tdl_core::now_unix_ms())
                .await?;
        }
        if payload_changed {
            state.reset_payload(&chosen.location);
        }
        endpoint.apply_refreshed_location(chosen.location).await;
        if payload_changed {
            if let Some(w) = writer {
                w.reset_total_size(0).await?;
            }
            self.pool.bus().emit_stream_progress(
                state.snapshot(task, task.state),
                &state.payload,
                true,
                true,
            );
        } else if previous_size != task.media.as_ref().and_then(|m| m.size) {
            self.emit_stream_progress(task, state, true);
        }
        Ok(())
    }

    fn emit_stream_progress(&self, task: &TransferTask, state: &StreamState, force: bool) {
        self.pool.bus().emit_stream_progress(
            state.snapshot(task, task.state),
            &state.payload,
            force,
            false,
        );
    }

    async fn finalize_unknown_size_download(
        &self,
        task: &mut TransferTask,
        writer_opt: &mut Option<BoundedDiskWriter>,
        state: &StreamState,
    ) -> Result<StagedDownload, EngineError> {
        let offset = state.offset;
        self.clear_rate_limit_and_flush(task).await?;
        let header_crc = writer_opt
            .as_ref()
            .ok_or_else(|| EngineError::Io("disk writer closed".into()))?
            .set_total_size(offset)
            .await?;
        task.bitmap = ChunkBitmap::new(offset);
        task.bitmap.mark_range_done(0, offset);
        task.updated_at_ms = tdl_core::now_unix_ms();
        if offset == 0
            && let Some(media) = task.media.as_mut()
        {
            // Startup recovery distinguishes an observed EOF from an unknown size.
            media.size = Some(0);
        }
        self.storage.upsert_task_with_crc(task, header_crc).await?;
        let writer = writer_opt
            .take()
            .ok_or_else(|| EngineError::Io("disk writer closed".into()))?;
        let final_progress = state.snapshot(task, TransferState::Completed);
        Ok(StagedDownload {
            writer,
            final_progress,
            resumed_bytes: 0,
            mtime: state.mtime,
        })
    }
}
