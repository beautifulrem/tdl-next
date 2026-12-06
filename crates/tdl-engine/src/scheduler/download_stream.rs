use std::time::Instant;

use bytes::Bytes;
use tdl_core::{ChunkBitmap, TransferKind, TransferState, TransferTask};
use tdl_protocol::{CdnRedirectInfo, ProtocolError};

use super::download_common::{
    ChunkFetchParams, FloodStateTarget, ProgressParams, count_file_migrate, extract_flood_wait,
};
use super::resume::{clamp_unknown_size_limit, now_unix_ms, select_matching_media};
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
        let mut loc = req.media.location.clone();
        let mut cdn_redirect: Option<CdnRedirectInfo> = None;
        let mut offset = 0u64;
        let part_size = self.config.app.part_size;
        let mut mtime: Option<i32> = None;
        let mut refreshes = 0u32;
        let mut retries = 0u32;
        let mut flood_retries = 0u32;
        let mut migrates = 0u32;
        let max_flood_retries = self.config.max_chunk_retries.max(3);
        let mut chunks_done = 0u64;
        let mut force_master = false;
        let started_at = Instant::now();

        loop {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }

            let req_limit = clamp_unknown_size_limit(offset, part_size)?;
            let dc_id = loc.dc_id();
            let using_cdn = !force_master && cdn_redirect.is_some();
            let effective_dc = if using_cdn {
                cdn_redirect.as_ref().map_or(dc_id, |r| r.dc_id)
            } else {
                dc_id
            };
            let req_start = Instant::now();
            let fetch_res = self
                .fetch_download_chunk(
                    ChunkFetchParams {
                        task_id: Some(task.id),
                        location: &loc,
                        cdn_redirect: cdn_redirect.as_ref(),
                        offset,
                        limit: req_limit,
                        precise: false,
                        force_master,
                        takeout_id: req.takeout.as_ref().map(|t| t.id()),
                    },
                    cancel,
                )
                .await?;

            match fetch_res {
                Ok(chunk) => {
                    retries = 0;
                    flood_retries = 0;
                    migrates = 0;
                    self.pool
                        .adaptive()
                        .on_chunk_success(effective_dc, req_start.elapsed());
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
                        if using_cdn
                            && got_len < req_limit as usize
                            && !next_offset.is_multiple_of(4096)
                        {
                            // A short unaligned CDN chunk may be a mid-file CDN truncation rather
                            // than EOF; re-fetch this aligned offset from the master DC to verify.
                            force_master = true;
                            continue;
                        }
                        let write_off = offset;
                        let writer = writer_opt
                            .as_ref()
                            .ok_or_else(|| EngineError::Io("disk writer closed".into()))?;
                        writer
                            .write_chunk(write_off, Bytes::from(chunk.bytes))
                            .await?;
                        offset = next_offset;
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
                    if got_len == 0 || (got_len < req_limit as usize && !using_cdn) {
                        let writer = writer_opt
                            .take()
                            .ok_or_else(|| EngineError::Io("disk writer closed".into()))?;
                        let header_crc = writer.set_total_size(offset).await?;
                        let now_ms = now_unix_ms();
                        task.bitmap = ChunkBitmap::new(offset);
                        task.bitmap.mark_range_done(0, offset)?;
                        task.updated_at_ms = now_ms;
                        if offset == 0
                            && let Some(media) = task.media.as_mut()
                        {
                            // Startup recovery distinguishes an observed EOF from an unknown size.
                            media.size = Some(0);
                        }
                        self.storage.upsert_task_with_crc(task, header_crc).await?;
                        self.storage.flush().await?;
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
                        return Ok(KernelDownloadResult {
                            task_id: task.id,
                            destination: dest,
                            total_bytes: offset,
                            resumed_bytes: 0,
                            mtime,
                        });
                    }
                }
                Err(ProtocolError::CdnRedirect(redirect)) => {
                    cdn_redirect = Some(*redirect);
                }
                Err(ProtocolError::FileMigrate { dc_id: target_dc }) => {
                    count_file_migrate(&mut migrates, offset)?;
                    loc = loc.with_dc_id(target_dc);
                    cdn_redirect = None;
                }
                Err(ProtocolError::FileReferenceExpired) => {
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
                            max_flood_retries,
                            &mut flood_target,
                            cancel,
                        )
                        .await?;
                    let chosen = select_matching_media(&refreshed, &loc).ok_or_else(|| {
                        EngineError::NotFound("refreshed origin returned no matching media".into())
                    })?;
                    let payload_changed =
                        !crate::scheduler::resume::same_download_payload(&loc, &chosen.location);
                    loc = chosen.location;
                    cdn_redirect = None;
                    if payload_changed {
                        if let Some(w) = writer_opt.as_ref() {
                            w.reset_total_size(0).await?;
                        }
                        offset = 0;
                        chunks_done = 0;
                    }
                }
                Err(ProtocolError::SlowmodeWait { seconds }) => {
                    self.handle_slowmode_wait(task.id, effective_dc, seconds, cancel)
                        .await?;
                }
                Err(ProtocolError::TransientDisconnect(msg)) => {
                    self.handle_transient_disconnect(
                        effective_dc,
                        &mut retries,
                        self.config.max_chunk_retries,
                        || msg,
                        cancel,
                    )
                    .await?;
                }
                Err(err) => {
                    if let Some((flood_dc, seconds, premium)) =
                        extract_flood_wait(&err, effective_dc)
                    {
                        self.record_and_check_flood_retry(
                            &mut flood_retries,
                            max_flood_retries,
                            flood_dc,
                            seconds,
                            premium,
                        )?;
                        let task_id = task.id;
                        let mut flood_target = FloodStateTarget::Task(task);
                        self.handle_download_flood_wait(
                            task_id,
                            &mut flood_target,
                            flood_dc,
                            seconds,
                            premium,
                            cancel,
                        )
                        .await?;
                    } else {
                        return Err(EngineError::from(err));
                    }
                }
            }
        }
    }
}
