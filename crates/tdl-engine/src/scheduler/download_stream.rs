use std::time::Instant;

use bytes::Bytes;
use tdl_core::{ChunkBitmap, TransferKind, TransferState, TransferTask};

use super::download_common::{
    ChunkEndpointState, ChunkRequest, ChunkRetryCounters, ChunkRetryPolicy, FetchAttempt,
    FloodHandler, FloodStateTarget, ProgressParams, build_progress_snapshot, fetch_chunk_resilient,
    refresh_file_reference_with_flood_retry,
};
use super::resume::{
    clamp_unknown_size_limit, now_unix_ms, same_download_payload, select_matching_media,
};
use super::{FinalizedDownload, KernelDownloadRequest, KernelDownloadResult, TransferKernel};
use crate::CancelToken;
use crate::disk::{BoundedDiskWriter, StagingPaths};
use crate::error::EngineError;

struct StreamState {
    offset: u64,
    chunks_done: u64,
    mtime: Option<i32>,
    refreshes: u32,
    force_master: bool,
    counters: ChunkRetryCounters,
    started_at: Instant,
}

impl StreamState {
    fn new(initial_refreshes: u32) -> Self {
        Self {
            offset: 0,
            chunks_done: 0,
            mtime: None,
            refreshes: initial_refreshes,
            force_master: false,
            counters: ChunkRetryCounters::default(),
            started_at: Instant::now(),
        }
    }

    fn reset_payload(&mut self) {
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
    ) -> Result<FinalizedDownload, EngineError> {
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
    ) -> Result<FinalizedDownload, EngineError> {
        let endpoint = ChunkEndpointState::new(req.media.location.clone());
        let policy = ChunkRetryPolicy {
            takeout_id: req.takeout.as_ref().map(|t| t.id()),
            max_retries: self.config.max_chunk_retries,
            max_flood_retries: self.config.max_chunk_retries.max(3),
            overwrite_cdn: true,
            notify_migrate: true,
            probe_settled: None,
        };
        let part_size = self.config.app.part_size;
        let mut state = StreamState::new(initial_refreshes);

        loop {
            let req_limit = clamp_unknown_size_limit(state.offset, part_size)?;
            let task_id = task.id;
            let mut flood_handler = FloodHandler::Kernel {
                kernel: self,
                task_id,
                target: FloodStateTarget::Task(task),
            };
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
                    if chunk.mtime > 0 && state.mtime.is_none() {
                        state.mtime = Some(chunk.mtime);
                    }
                    let got_len = chunk.bytes.len();
                    if got_len > req_limit as usize {
                        return Err(EngineError::Protocol(format!(
                            "stream chunk length {got_len} exceeds requested limit {req_limit}"
                        )));
                    }
                    if chunk.offset != state.offset {
                        return Err(EngineError::Protocol(format!(
                            "unexpected stream chunk offset {} (expected {})",
                            chunk.offset, state.offset
                        )));
                    }
                    let next_offset = state.offset.saturating_add(got_len as u64);
                    if got_len > 0
                        && used_cdn
                        && got_len < req_limit as usize
                        && !next_offset.is_multiple_of(4096)
                    {
                        // A short unaligned CDN chunk may be mid-file truncation rather than
                        // EOF; re-fetch this aligned offset from the master DC to verify.
                        state.force_master = true;
                        continue;
                    }
                    let eof = got_len == 0 || (got_len < req_limit as usize && !used_cdn);
                    if let Some(expected) = task.media.as_ref().and_then(|media| media.size)
                        && (next_offset > expected || (eof && next_offset != expected))
                    {
                        return Err(EngineError::Integrity(format!(
                            "stream reached {next_offset} bytes, expected {expected} after file reference refresh"
                        )));
                    }
                    if got_len > 0 {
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
                            .finalize_unknown_size_download(req, task, writer_opt, &state)
                            .await;
                    }
                }
                FetchAttempt::FileMigrated => {
                    if let Some(media) = task.media.as_mut() {
                        media.location = endpoint.location.read().await.clone();
                        self.storage
                            .update_task_media(task.id, media, 0, None, now_unix_ms())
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
        let task_id = task.id;
        let max_flood_retries = self.config.max_chunk_retries.max(3);
        let mut flood_handler = FloodHandler::Kernel {
            kernel: self,
            task_id,
            target: FloodStateTarget::Task(task),
        };
        let refreshed = refresh_file_reference_with_flood_retry(
            &self.pool,
            origin,
            max_flood_retries,
            &mut flood_handler,
            cancel,
        )
        .await?;
        let cur_loc = endpoint.location.read().await.clone();
        let chosen = select_matching_media(&refreshed, &cur_loc).ok_or_else(|| {
            EngineError::NotFound("refreshed origin returned no matching media".into())
        })?;
        let payload_changed = !same_download_payload(&cur_loc, &chosen.location);
        let previous_size = task.media.as_ref().and_then(|m| m.size);
        if let Some(media) = task.media.as_mut() {
            // A later refresh can omit the size; retain it only for the same payload.
            if payload_changed || chosen.size.is_some() {
                media.size = chosen.size;
            }
            media.location = chosen.location.clone();
            self.storage
                .update_task_media(task.id, media, 0, None, now_unix_ms())
                .await?;
        }
        endpoint.apply_refreshed_location(chosen.location).await;
        if payload_changed {
            if let Some(w) = writer {
                w.reset_total_size(0).await?;
            }
            state.reset_payload();
        }
        if payload_changed || previous_size != task.media.as_ref().and_then(|m| m.size) {
            self.emit_stream_progress(task, state, true);
        }
        Ok(())
    }

    fn emit_stream_progress(&self, task: &TransferTask, state: &StreamState, force: bool) {
        self.emit_progress(ProgressParams {
            task_id: task.id,
            namespace: &task.namespace,
            kind: TransferKind::Download,
            state: task.state,
            bytes_done: state.offset,
            resumed_bytes: 0,
            total_bytes: task.media.as_ref().and_then(|m| m.size).unwrap_or_default(),
            chunks_done: state.chunks_done,
            total_chunks: state.chunks_done,
            started_at: state.started_at,
            active_workers: 1,
            target_workers: 1,
            force,
        });
    }

    async fn finalize_unknown_size_download(
        &self,
        req: &KernelDownloadRequest,
        task: &mut TransferTask,
        writer_opt: &mut Option<BoundedDiskWriter>,
        state: &StreamState,
    ) -> Result<FinalizedDownload, EngineError> {
        let offset = state.offset;
        self.clear_rate_limit_and_flush(task).await?;
        let header_crc = writer_opt
            .as_ref()
            .ok_or_else(|| EngineError::Io("disk writer closed".into()))?
            .set_total_size(offset)
            .await?;
        task.bitmap = ChunkBitmap::new(offset);
        task.bitmap.mark_range_done(0, offset);
        task.updated_at_ms = now_unix_ms();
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
        let dest = writer.finalize(req.overwrite, state.mtime).await?;
        let final_progress = build_progress_snapshot(ProgressParams {
            task_id: task.id,
            namespace: &req.namespace,
            kind: TransferKind::Download,
            state: TransferState::Completed,
            bytes_done: offset,
            resumed_bytes: 0,
            total_bytes: offset,
            chunks_done: state.chunks_done,
            total_chunks: state.chunks_done,
            started_at: state.started_at,
            active_workers: 0,
            target_workers: 1,
            force: true,
        });
        Ok(FinalizedDownload {
            result: KernelDownloadResult {
                task_id: task.id,
                destination: dest,
                total_bytes: offset,
                resumed_bytes: 0,
                mtime: state.mtime,
            },
            final_progress,
        })
    }
}
