use std::sync::atomic::Ordering;
use std::time::Instant;

use bytes::Bytes;
use tdl_core::{ChunkBitmap, TransferKind, TransferState, TransferTask};

use super::download_common::{
    ChunkEndpointState, ChunkRequest, ChunkRetryCounters, ChunkRetryPolicy, FetchAttempt,
    FloodHandler, FloodStateTarget, ProgressParams, fetch_chunk_resilient,
};
use super::resume::{
    clamp_unknown_size_limit, now_unix_ms, same_download_payload, select_matching_media,
};
use super::{KernelDownloadRequest, KernelDownloadResult, TransferKernel};
use crate::CancelToken;
use crate::disk::{BoundedDiskWriter, StagingPaths};
use crate::error::EngineError;

impl TransferKernel {
    pub(super) async fn run_unknown_size_download(
        &self,
        req: &KernelDownloadRequest,
        task: &mut TransferTask,
        paths: &StagingPaths,
        cancel: &CancelToken,
    ) -> Result<KernelDownloadResult, EngineError> {
        let mut writer_opt =
            Some(BoundedDiskWriter::open(paths.clone(), 0, false, &self.config.disk).await?);
        let res = self
            .run_unknown_size_download_inner(req, task, &mut writer_opt, cancel)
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
        cancel: &CancelToken,
    ) -> Result<KernelDownloadResult, EngineError> {
        let endpoint = ChunkEndpointState::new(req.media.location.clone());
        let policy = ChunkRetryPolicy {
            task_id: Some(task.id),
            takeout_id: req.takeout.as_ref().map(|t| t.id()),
            max_retries: self.config.max_chunk_retries,
            max_flood_retries: self.config.max_chunk_retries.max(3),
            overwrite_cdn: true,
            record_adaptive: true,
            notify_migrate: false,
            probe_settled: None,
        };
        let part_size = self.config.app.part_size;
        let mut offset = 0u64;
        let mut mtime: Option<i32> = None;
        let mut refreshes = 0u32;
        let mut chunks_done = 0u64;
        let mut force_master = false;
        let mut counters = ChunkRetryCounters::default();
        let started_at = Instant::now();

        loop {
            let req_limit = clamp_unknown_size_limit(offset, part_size)?;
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
                    offset,
                    limit: req_limit,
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
                    if chunk.mtime > 0 && mtime.is_none() {
                        mtime = Some(chunk.mtime);
                    }
                    let got_len = chunk.bytes.len();
                    if got_len > 0 {
                        if chunk.offset != offset {
                            return Err(EngineError::Protocol(format!(
                                "unexpected stream chunk offset {} (expected {offset})",
                                chunk.offset
                            )));
                        }
                        let next_offset = offset.saturating_add(got_len as u64);
                        if used_cdn
                            && got_len < req_limit as usize
                            && !next_offset.is_multiple_of(4096)
                        {
                            // A short unaligned CDN chunk may be mid-file truncation rather than
                            // EOF; re-fetch this aligned offset from the master DC to verify.
                            force_master = true;
                            continue;
                        }
                        let writer = writer_opt
                            .as_ref()
                            .ok_or_else(|| EngineError::Io("disk writer closed".into()))?;
                        writer.write_chunk(offset, Bytes::from(chunk.bytes)).await?;
                        offset = next_offset;
                        counters = ChunkRetryCounters::default();
                        chunks_done += 1;
                        self.emit_progress(ProgressParams {
                            task_id: task.id,
                            namespace: &req.namespace,
                            kind: TransferKind::Download,
                            state: TransferState::Running,
                            bytes_done: offset,
                            resumed_bytes: 0,
                            total_bytes: 0,
                            chunks_done,
                            total_chunks: chunks_done,
                            started_at,
                            eta_override: None,
                            active_workers: 1,
                            target_workers: 1,
                            force: false,
                        });
                    }
                    if got_len == 0 || (got_len < req_limit as usize && !used_cdn) {
                        return self
                            .finalize_unknown_size_download(
                                req,
                                task,
                                writer_opt,
                                offset,
                                chunks_done,
                                mtime,
                                started_at,
                            )
                            .await;
                    }
                }
                FetchAttempt::FileMigrated => {}
                FetchAttempt::FileReferenceExpired { .. } => {
                    refreshes += 1;
                    if refreshes > self.config.max_file_ref_refreshes {
                        return Err(EngineError::Protocol(
                            "file reference expired too many times".into(),
                        ));
                    }
                    let task_id = task.id;
                    let mut flood_target = FloodStateTarget::Task(task);
                    let refreshed = self
                        .refresh_file_reference_with_flood_retry(
                            task_id,
                            &req.media.origin,
                            policy.max_flood_retries,
                            &mut flood_target,
                            cancel,
                        )
                        .await?;
                    let cur_loc = endpoint.location.read().await.clone();
                    let chosen = select_matching_media(&refreshed, &cur_loc).ok_or_else(|| {
                        EngineError::NotFound("refreshed origin returned no matching media".into())
                    })?;
                    let payload_changed = !same_download_payload(&cur_loc, &chosen.location);
                    *endpoint.location.write().await = chosen.location;
                    *endpoint.cdn_redirect.write().await = None;
                    endpoint.refresh_epoch.fetch_add(1, Ordering::Release);
                    if payload_changed {
                        if let Some(w) = writer_opt.as_ref() {
                            w.reset_total_size(0).await?;
                        }
                        offset = 0;
                        counters = ChunkRetryCounters::default();
                        chunks_done = 0;
                        mtime = None;
                        force_master = false;
                    }
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "finalizes unknown-size download once EOF is observed"
    )]
    async fn finalize_unknown_size_download(
        &self,
        req: &KernelDownloadRequest,
        task: &mut TransferTask,
        writer_opt: &mut Option<BoundedDiskWriter>,
        offset: u64,
        chunks_done: u64,
        mtime: Option<i32>,
        started_at: Instant,
    ) -> Result<KernelDownloadResult, EngineError> {
        self.clear_rate_limit_and_flush(task).await?;
        let header_crc = writer_opt
            .as_ref()
            .ok_or_else(|| EngineError::Io("disk writer closed".into()))?
            .set_total_size(offset)
            .await?;
        task.bitmap = ChunkBitmap::new(offset);
        task.bitmap.mark_range_done(0, offset)?;
        task.updated_at_ms = now_unix_ms();
        if offset == 0
            && let Some(media) = task.media.as_mut()
        {
            // Startup recovery distinguishes an observed EOF from an unknown size.
            media.size = Some(0);
        }
        self.storage.upsert_task_with_crc(task, header_crc).await?;
        self.storage.flush().await?;
        let writer = writer_opt
            .take()
            .ok_or_else(|| EngineError::Io("disk writer closed".into()))?;
        let dest = writer
            .finalize(req.overwrite, mtime, self.config.disk.fsync_on_finalize)
            .await?;
        self.emit_progress(ProgressParams {
            task_id: task.id,
            namespace: &req.namespace,
            kind: TransferKind::Download,
            state: TransferState::Completed,
            bytes_done: offset,
            resumed_bytes: 0,
            total_bytes: offset,
            chunks_done,
            total_chunks: chunks_done.max(1),
            started_at,
            eta_override: Some(0),
            active_workers: 0,
            target_workers: 1,
            force: true,
        });
        Ok(KernelDownloadResult {
            task_id: task.id,
            destination: dest,
            total_bytes: offset,
            resumed_bytes: 0,
            mtime,
        })
    }
}
