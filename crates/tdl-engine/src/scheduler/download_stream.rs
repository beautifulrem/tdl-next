use std::time::{Duration, Instant};

use bytes::Bytes;
use tdl_core::{ChunkBitmap, TransferKind, TransferState, TransferTask};
use tdl_protocol::{CdnRedirectInfo, MediaLanePurpose, ProtocolError};

use super::resume::{clamp_unknown_size_limit, now_unix_ms, select_matching_media};
use super::{KernelDownloadRequest, KernelDownloadResult, TransferKernel};
use crate::cancel::CancelToken;
use crate::disk::{BoundedDiskWriter, StagingPaths};
use crate::error::EngineError;
use crate::events::{EngineEvent, TaskProgressSnapshot};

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
        let max_flood_retries = self.config.max_chunk_retries.max(3);
        let mut chunks_done = 0u64;
        let started_at = Instant::now();

        loop {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }

            let req_limit = clamp_unknown_size_limit(offset, part_size, false)?;
            let dc_id = loc.dc_id();
            let effective_dc = cdn_redirect.as_ref().map_or(dc_id, |r| r.dc_id);
            let req_start = Instant::now();
            let fetch_res = if let Some(ref redirect) = cdn_redirect {
                self.pool
                    .cooldowns()
                    .wait_dc_ready(redirect.dc_id, Some(task.id), cancel, self.pool.bus())
                    .await?;
                tokio::select! {
                    r = self.pool.media_pool().get_cdn_file_chunk(
                        redirect,
                        dc_id,
                        offset,
                        req_limit,
                        false,
                    ) => r,
                    () = cancel.cancelled() => return Err(EngineError::Canceled),
                }
            } else {
                match self
                    .pool
                    .acquire_media_lane_proto(
                        dc_id,
                        MediaLanePurpose::Download,
                        Some(task.id),
                        cancel,
                    )
                    .await?
                {
                    Ok(lease) => {
                        tokio::select! {
                            r = self.pool.media_pool().get_file_chunk(
                                &lease,
                                &loc,
                                offset,
                                req_limit,
                                false,
                                true,
                                req.takeout.as_ref().map(|t| t.id()),
                            ) => r,
                            () = cancel.cancelled() => return Err(EngineError::Canceled),
                        }
                    }
                    Err(proto_err) => Err(proto_err),
                }
            };

            match fetch_res {
                Ok(chunk) => {
                    retries = 0;
                    flood_retries = 0;
                    self.pool.adaptive().on_chunk_success(
                        effective_dc,
                        req_start.elapsed(),
                        chunk.bytes.len(),
                    );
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
                        let write_off = offset;
                        let writer = writer_opt
                            .as_ref()
                            .ok_or_else(|| EngineError::Io("disk writer closed".into()))?;
                        writer
                            .write_chunk(write_off, Bytes::from(chunk.bytes))
                            .await?;
                        offset = write_off.saturating_add(got_len as u64);
                        chunks_done += 1;
                        let elapsed = started_at.elapsed().as_secs_f64().max(0.001);
                        let bps = (offset as f64 / elapsed) as u64;
                        self.pool.bus().emit_progress(
                            TaskProgressSnapshot {
                                task_id: task.id,
                                namespace: req.namespace.clone(),
                                kind: TransferKind::Download,
                                state: TransferState::Running,
                                bytes_done: offset,
                                total_bytes: 0,
                                chunks_done,
                                total_chunks: chunks_done,
                                bytes_per_sec: bps,
                                eta_seconds: None,
                                active_workers: 1,
                                target_workers: 1,
                                updated_at_ms: now_unix_ms(),
                            },
                            false,
                        );
                    }
                    let is_cdn = cdn_redirect.is_some();
                    if got_len == 0
                        || (got_len < req_limit as usize
                            && (!is_cdn || !offset.is_multiple_of(4096)))
                    {
                        let writer = writer_opt
                            .take()
                            .ok_or_else(|| EngineError::Io("disk writer closed".into()))?;
                        let header_crc = writer.set_total_size(offset).await?;
                        let now_ms = now_unix_ms();
                        task.bitmap = ChunkBitmap::new(offset);
                        task.bitmap.mark_range_done(0, offset)?;
                        task.updated_at_ms = now_ms;
                        self.storage.upsert_task_with_crc(task, header_crc).await?;
                        if offset > 0 {
                            self.storage
                                .mark_chunk_done(task.id, offset, 0, offset, header_crc, now_ms)
                                .await?;
                        }
                        self.storage.flush().await?;
                        let dest = writer
                            .finalize(req.overwrite, mtime, self.config.disk.fsync_on_finalize)
                            .await?;
                        let elapsed = started_at.elapsed().as_secs_f64().max(0.001);
                        let bps = (offset as f64 / elapsed) as u64;
                        self.pool.bus().emit_progress(
                            TaskProgressSnapshot {
                                task_id: task.id,
                                namespace: req.namespace.clone(),
                                kind: TransferKind::Download,
                                state: TransferState::Completed,
                                bytes_done: offset,
                                total_bytes: offset,
                                chunks_done,
                                total_chunks: chunks_done.max(1),
                                bytes_per_sec: bps,
                                eta_seconds: Some(0),
                                active_workers: 0,
                                target_workers: 1,
                                updated_at_ms: now_unix_ms(),
                            },
                            true,
                        );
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
                    loc = loc.with_dc_id(target_dc);
                }
                Err(ProtocolError::FileReferenceExpired) => {
                    refreshes += 1;
                    if refreshes > self.config.max_file_ref_refreshes {
                        return Err(EngineError::Protocol(
                            "file reference expired too many times".into(),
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
                            .wait_dc_ready(home_dc, Some(task.id), cancel, self.pool.bus())
                            .await?;
                        let res = tokio::select! {
                            r = self.pool.backend().refresh_file_reference(&req.media.origin) => r,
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
                                if refresh_floods > max_flood_retries {
                                    return Err(EngineError::RateLimited { seconds, premium });
                                }
                                self.pool.adaptive().on_rate_limit_or_error(flood_dc, true);
                                self.wait_stream_flood(task, flood_dc, seconds, premium, cancel)
                                    .await?;
                            }
                            Err(ProtocolError::FloodWait { seconds, premium }) => {
                                refresh_floods += 1;
                                if refresh_floods > max_flood_retries {
                                    return Err(EngineError::RateLimited { seconds, premium });
                                }
                                self.pool.adaptive().on_rate_limit_or_error(home_dc, true);
                                self.wait_stream_flood(task, home_dc, seconds, premium, cancel)
                                    .await?;
                            }
                            Err(other) => return Err(EngineError::from(other)),
                        }
                    };
                    let chosen = select_matching_media(&refreshed, &loc).ok_or_else(|| {
                        EngineError::NotFound("refreshed origin returned no matching media".into())
                    })?;
                    loc = chosen.location;
                    cdn_redirect = None;
                }
                Err(ProtocolError::DcFloodWait {
                    dc_id: flood_dc,
                    seconds,
                    premium,
                }) => {
                    flood_retries += 1;
                    if flood_retries > max_flood_retries {
                        return Err(EngineError::RateLimited { seconds, premium });
                    }
                    self.pool.adaptive().on_rate_limit_or_error(flood_dc, true);
                    self.wait_stream_flood(task, flood_dc, seconds, premium, cancel)
                        .await?;
                }
                Err(ProtocolError::FloodWait { seconds, premium }) => {
                    flood_retries += 1;
                    if flood_retries > max_flood_retries {
                        return Err(EngineError::RateLimited { seconds, premium });
                    }
                    self.pool
                        .adaptive()
                        .on_rate_limit_or_error(effective_dc, true);
                    self.wait_stream_flood(task, effective_dc, seconds, premium, cancel)
                        .await?;
                }
                Err(ProtocolError::SlowmodeWait { seconds }) => {
                    let until_ms = self.pool.cooldowns().record_slowmode(0, seconds);
                    self.pool.bus().emit(EngineEvent::RateLimitWait {
                        task_id: Some(task.id),
                        dc_id: Some(effective_dc),
                        peer_id: None,
                        wait_seconds: seconds,
                        premium: false,
                        kind: crate::events::RateLimitKind::SlowmodeWait,
                        until_ms,
                    });
                    self.pool
                        .cooldowns()
                        .wait_slowmode_ready(0, Some(task.id), cancel, self.pool.bus())
                        .await?;
                }
                Err(ProtocolError::TransientDisconnect(msg)) => {
                    self.pool
                        .adaptive()
                        .on_rate_limit_or_error(effective_dc, false);
                    retries += 1;
                    if retries > self.config.max_chunk_retries {
                        return Err(EngineError::Protocol(msg));
                    }
                    let backoff_ms = (50u64 << (retries - 1).min(5)).min(2000);
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                        () = cancel.cancelled() => return Err(EngineError::Canceled),
                    }
                }
                Err(other) => return Err(EngineError::from(other)),
            }
        }
    }

    async fn wait_stream_flood(
        &self,
        task: &mut TransferTask,
        flood_dc: i32,
        seconds: u32,
        premium: bool,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let until_ms = self
            .pool
            .cooldowns()
            .record_dc_flood(flood_dc, seconds, premium);
        if task.state == TransferState::Running {
            let now = now_unix_ms();
            if let Ok(updated) = self
                .storage
                .update_task_state(
                    task.id,
                    TransferState::WaitingRateLimit,
                    None,
                    Some(until_ms),
                    now,
                )
                .await
            {
                *task = updated;
                self.pool.bus().emit(EngineEvent::TaskStateChanged {
                    task_id: task.id,
                    from: Some(TransferState::Running),
                    to: TransferState::WaitingRateLimit,
                    reason: Some(format!("flood wait {seconds}s (premium={premium})")),
                    at_ms: now,
                });
            }
        }
        self.pool
            .cooldowns()
            .wait_dc_ready(flood_dc, Some(task.id), cancel, self.pool.bus())
            .await?;
        if task.state == TransferState::WaitingRateLimit {
            let now = now_unix_ms();
            if let Ok(updated) = self
                .storage
                .update_task_state(task.id, TransferState::Running, None, None, now)
                .await
            {
                *task = updated;
                self.pool.bus().emit(EngineEvent::TaskStateChanged {
                    task_id: task.id,
                    from: Some(TransferState::WaitingRateLimit),
                    to: TransferState::Running,
                    reason: None,
                    at_ms: now,
                });
            }
        }
        Ok(())
    }
}
