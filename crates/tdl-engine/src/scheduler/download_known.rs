use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tdl_core::{
    ChunkAlign, ChunkBitmap, ChunkSpec, Namespace, TransferId, TransferKind, TransferState,
    TransferTask,
};
use tdl_protocol::{CdnRedirectInfo, FileLocation, MediaLanePurpose, ProtocolError};
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinSet;

use super::resume::{now_unix_ms, plan_gap_chunks, select_matching_media};
use super::{ActiveWorkerGuard, KernelDownloadRequest, KernelDownloadResult, TransferKernel};
use crate::cancel::CancelToken;
use crate::disk::{BoundedDiskWriter, StagingPaths};
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel, TaskProgressSnapshot};

#[derive(Debug, Clone, Copy)]
struct QueuedChunk {
    spec: ChunkSpec,
    force_master: bool,
}

struct DownloadSharedState {
    task_id: TransferId,
    namespace: Namespace,
    part_size: i32,
    align: ChunkAlign,
    total_size: AtomicU64,
    origin: tdl_core::OriginRef,
    location: RwLock<FileLocation>,
    cdn_redirect: RwLock<Option<CdnRedirectInfo>>,
    bitmap: Mutex<ChunkBitmap>,
    queue: Mutex<VecDeque<QueuedChunk>>,
    refresh_lock: Mutex<()>,
    size_epoch_lock: RwLock<()>,
    refresh_epoch: AtomicU64,
    refresh_count: AtomicU32,
    chunks_done: AtomicU64,
    total_chunks: AtomicU64,
    active_workers: AtomicU64,
    mtime: Mutex<Option<i32>>,
    rate_limit_lock: Mutex<()>,
    task_state: Mutex<TransferState>,
    started_at: Instant,
    resumed_bytes: u64,
    header_flushed: AtomicBool,
    probe_settled: AtomicBool,
    takeout_id: Option<tdl_core::TakeoutSessionId>,
    max_file_ref_refreshes: u32,
    max_chunk_retries: u32,
}

impl TransferKernel {
    pub(super) async fn run_known_size_download(
        &self,
        req: &KernelDownloadRequest,
        task: &mut TransferTask,
        paths: &StagingPaths,
        total_size: u64,
        cancel: &CancelToken,
    ) -> Result<KernelDownloadResult, EngineError> {
        let resumed_bytes = task.bitmap.completed_bytes();
        let has_resume = resumed_bytes > 0 && !req.restart;
        let writer = Arc::new(
            BoundedDiskWriter::open(paths.clone(), total_size, has_resume, &self.config.disk)
                .await?,
        );

        if total_size == 0 {
            let dest = Arc::try_unwrap(writer)
                .map_err(|_| EngineError::Io("disk writer still referenced".into()))?
                .finalize(req.overwrite, None, self.config.disk.fsync_on_finalize)
                .await?;
            self.storage.flush().await?;
            return Ok(KernelDownloadResult {
                task_id: task.id,
                destination: dest,
                total_bytes: 0,
                resumed_bytes: 0,
                mtime: None,
            });
        }

        let initial_chunks = task
            .bitmap
            .missing_aligned_chunks(self.config.app.part_size, self.config.align)?;
        let total_chunks = (initial_chunks.len() as u64).max(1);

        let shared = Arc::new(DownloadSharedState {
            task_id: task.id,
            namespace: req.namespace.clone(),
            part_size: self.config.app.part_size,
            align: self.config.align,
            total_size: AtomicU64::new(total_size),
            origin: req.media.origin.clone(),
            location: RwLock::new(req.media.location.clone()),
            cdn_redirect: RwLock::new(None),
            bitmap: Mutex::new(task.bitmap.clone()),
            queue: Mutex::new(
                initial_chunks
                    .into_iter()
                    .map(|spec| QueuedChunk {
                        spec,
                        force_master: false,
                    })
                    .collect(),
            ),
            refresh_lock: Mutex::new(()),
            size_epoch_lock: RwLock::new(()),
            refresh_epoch: AtomicU64::new(0),
            refresh_count: AtomicU32::new(0),
            chunks_done: AtomicU64::new(0),
            total_chunks: AtomicU64::new(total_chunks),
            active_workers: AtomicU64::new(0),
            mtime: Mutex::new(None),
            rate_limit_lock: Mutex::new(()),
            task_state: Mutex::new(task.state),
            started_at: Instant::now(),
            resumed_bytes,
            header_flushed: AtomicBool::new(false),
            probe_settled: AtomicBool::new(false),
            takeout_id: req.takeout.as_ref().map(|t| t.id()),
            max_file_ref_refreshes: self.config.max_file_ref_refreshes,
            max_chunk_retries: self.config.max_chunk_retries,
        });

        let mut workers = JoinSet::new();
        let mut first_err: Option<EngineError> = None;

        loop {
            if cancel.is_cancelled() {
                first_err = Some(EngineError::Canceled);
                break;
            }

            let master_dc = shared.location.read().await.dc_id();
            let cur_dc = shared
                .cdn_redirect
                .read()
                .await
                .as_ref()
                .map_or(master_dc, |r| r.dc_id);
            let desired = self
                .pool
                .adaptive()
                .target_workers(cur_dc, self.config.app.threads);
            let spawn_cap = if shared.probe_settled.load(Ordering::Acquire) {
                desired
            } else {
                desired.min(1)
            };

            while workers.len() < spawn_cap {
                let next_spec = {
                    let mut q = shared.queue.lock().await;
                    q.pop_front()
                };
                let Some(spec) = next_spec else {
                    break;
                };
                let kernel = self.clone();
                let s = Arc::clone(&shared);
                let w = Arc::clone(&writer);
                let c = cancel.child_token();
                workers.spawn(async move { kernel.process_chunk_spec(s, w, spec, c).await });
            }

            if workers.is_empty() {
                let done = shared.bitmap.lock().await.is_complete();
                if done {
                    break;
                }
                let replan = {
                    let bm = shared.bitmap.lock().await;
                    bm.missing_aligned_chunks(self.config.app.part_size, self.config.align)?
                };
                if replan.is_empty() {
                    break;
                }
                shared
                    .queue
                    .lock()
                    .await
                    .extend(replan.into_iter().map(|spec| QueuedChunk {
                        spec,
                        force_master: false,
                    }));
                continue;
            }

            tokio::select! {
                Some(join_res) = workers.join_next() => {
                    match join_res {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            first_err = Some(err);
                            break;
                        }
                        Err(join_err) => {
                            first_err = Some(EngineError::Io(format!("chunk worker panicked: {join_err}")));
                            break;
                        }
                    }
                }
                () = cancel.cancelled() => {
                    first_err = Some(EngineError::Canceled);
                    break;
                }
            }
        }

        if let Some(err) = first_err {
            workers.abort_all();
            while workers.join_next().await.is_some() {}
            let _ = writer.flush().await;
            if let Ok(raw_writer) = Arc::try_unwrap(writer) {
                raw_writer.close().await;
            }
            let _ = self.storage.flush().await;
            let final_bm = shared.bitmap.lock().await.clone();
            task.bitmap = final_bm;
            task.state = *shared.task_state.lock().await;
            return Err(err);
        }

        let final_total = shared.total_size.load(Ordering::Acquire);
        let final_bm = shared.bitmap.lock().await.clone();
        task.bitmap = final_bm;
        task.state = *shared.task_state.lock().await;
        let mtime = *shared.mtime.lock().await;

        if task.state == TransferState::WaitingRateLimit {
            let now = now_unix_ms();
            *task = self
                .storage
                .update_task_state(task.id, TransferState::Running, None, None, now)
                .await?;
        }

        self.storage.flush().await?;
        let raw_writer = Arc::try_unwrap(writer)
            .map_err(|_| EngineError::Io("disk writer still held after workers finished".into()))?;
        let dest = raw_writer
            .finalize(req.overwrite, mtime, self.config.disk.fsync_on_finalize)
            .await?;

        self.emit_progress_snapshot(&shared, final_total, TransferState::Completed, true)
            .await;

        Ok(KernelDownloadResult {
            task_id: task.id,
            destination: dest,
            total_bytes: final_total,
            resumed_bytes,
            mtime,
        })
    }

    async fn process_chunk_spec(
        &self,
        shared: Arc<DownloadSharedState>,
        writer: Arc<BoundedDiskWriter>,
        qchunk: QueuedChunk,
        cancel: CancelToken,
    ) -> Result<(), EngineError> {
        let spec = qchunk.spec;
        let force_master = qchunk.force_master;
        shared.active_workers.fetch_add(1, Ordering::AcqRel);
        let _guard = ActiveWorkerGuard(&shared.active_workers);

        let initial_total = shared.total_size.load(Ordering::Acquire);
        let max_flood_retries = shared.max_chunk_retries.max(3);
        let mut transient_retries = 0u32;
        let mut flood_retries = 0u32;
        loop {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            if shared.total_size.load(Ordering::Acquire) != initial_total {
                return Ok(());
            }

            let attempt_epoch = shared.refresh_epoch.load(Ordering::Acquire);
            let loc = shared.location.read().await.clone();
            let redirect_opt = shared.cdn_redirect.read().await.clone();
            let dc_id = loc.dc_id();
            let used_cdn = !force_master && redirect_opt.is_some();
            let effective_dc = if used_cdn {
                redirect_opt.as_ref().map_or(dc_id, |r| r.dc_id)
            } else {
                dc_id
            };

            let req_start = Instant::now();
            let fetch_res = if !force_master && let Some(ref redirect) = redirect_opt {
                self.pool
                    .cooldowns()
                    .wait_dc_ready(
                        redirect.dc_id,
                        Some(shared.task_id),
                        &cancel,
                        self.pool.bus(),
                    )
                    .await?;
                tokio::select! {
                    r = self.pool.media_pool().get_cdn_file_chunk(
                        redirect,
                        dc_id,
                        spec.offset,
                        spec.limit,
                        spec.precise,
                    ) => r,
                    () = cancel.cancelled() => return Err(EngineError::Canceled),
                }
            } else {
                match self
                    .pool
                    .acquire_media_lane_proto(
                        dc_id,
                        MediaLanePurpose::Download,
                        Some(shared.task_id),
                        &cancel,
                    )
                    .await?
                {
                    Ok(lease) => {
                        tokio::select! {
                            r = self.pool.media_pool().get_file_chunk(
                                &lease,
                                &loc,
                                spec.offset,
                                spec.limit,
                                spec.precise,
                                !force_master,
                                shared.takeout_id,
                            ) => r,
                            () = cancel.cancelled() => return Err(EngineError::Canceled),
                        }
                    }
                    Err(proto_err) => Err(proto_err),
                }
            };

            match fetch_res {
                Ok(chunk) => {
                    shared.probe_settled.store(true, Ordering::Release);
                    let rtt = req_start.elapsed();
                    self.pool
                        .adaptive()
                        .on_chunk_success(effective_dc, rtt, chunk.bytes.len());

                    let bytes_done = {
                        let _size_guard = shared.size_epoch_lock.read().await;
                        let total_size = shared.total_size.load(Ordering::Acquire);
                        if total_size != initial_total {
                            return Ok(());
                        }

                        if chunk.mtime > 0 {
                            let mut mtime_guard = shared.mtime.lock().await;
                            if mtime_guard.is_none() {
                                *mtime_guard = Some(chunk.mtime);
                            }
                        }

                        let spec_end = spec
                            .offset
                            .saturating_add(spec.limit as u64)
                            .min(total_size);

                        if chunk.bytes.is_empty() {
                            if spec.offset < total_size {
                                return Err(EngineError::Io(format!(
                                    "unexpected empty chunk at offset {} (total_size={total_size})",
                                    spec.offset
                                )));
                            }
                            return Ok(());
                        }

                        if chunk.offset != spec.offset {
                            return Err(EngineError::Protocol(format!(
                                "unexpected download chunk offset {} (expected {})",
                                chunk.offset, spec.offset
                            )));
                        }
                        let max_expected_len = (spec_end - spec.offset) as usize;
                        let mut payload = chunk.bytes;
                        if payload.len() > max_expected_len {
                            payload.truncate(max_expected_len);
                        }
                        if payload.is_empty() {
                            return Ok(());
                        }

                        let written_len = payload.len() as u64;
                        let write_offset = spec.offset;
                        let crc_opt = writer
                            .write_chunk(write_offset, Bytes::from(payload))
                            .await?;

                        let now_ms = now_unix_ms();
                        let bytes_done = {
                            let mut bm = shared.bitmap.lock().await;
                            bm.mark_range_done(write_offset, written_len)?;
                            bm.completed_bytes()
                        };
                        self.storage
                            .mark_chunk_done(
                                shared.task_id,
                                total_size,
                                write_offset,
                                written_len,
                                crc_opt,
                                now_ms,
                            )
                            .await?;
                        if crc_opt.is_some() && !shared.header_flushed.swap(true, Ordering::AcqRel)
                        {
                            self.storage.flush().await?;
                        }

                        let covered_end = write_offset.saturating_add(written_len);
                        if covered_end < spec_end {
                            let align_bytes = shared.align.bytes();
                            let need_master_fallback = !covered_end.is_multiple_of(align_bytes)
                                || covered_end <= spec.offset;
                            if need_master_fallback && force_master {
                                return Err(EngineError::Io(format!(
                                    "master DC returned short chunk at offset {} (covered_end={covered_end}, spec_end={spec_end})",
                                    spec.offset
                                )));
                            }
                            let rem_specs = plan_gap_chunks(
                                covered_end,
                                spec_end,
                                shared.part_size,
                                shared.align,
                            )?;
                            if !rem_specs.is_empty() {
                                shared
                                    .total_chunks
                                    .fetch_add(rem_specs.len() as u64, Ordering::Relaxed);
                                let mut q = shared.queue.lock().await;
                                for s in rem_specs.into_iter().rev() {
                                    q.push_front(QueuedChunk {
                                        spec: s,
                                        force_master: need_master_fallback,
                                    });
                                }
                            }
                        }
                        bytes_done
                    };

                    shared.chunks_done.fetch_add(1, Ordering::Relaxed);
                    self.emit_progress_snapshot(&shared, bytes_done, TransferState::Running, false)
                        .await;
                    return Ok(());
                }
                Err(ProtocolError::CdnRedirect(redirect)) => {
                    {
                        let mut guard = shared.cdn_redirect.write().await;
                        if guard.is_none() {
                            *guard = Some(*redirect);
                        }
                    }
                    shared.probe_settled.store(true, Ordering::Release);
                    continue;
                }
                Err(ProtocolError::FileMigrate { dc_id: target_dc }) => {
                    let mut loc_guard = shared.location.write().await;
                    let updated = loc_guard.with_dc_id(target_dc);
                    *loc_guard = updated.clone();
                    drop(loc_guard);

                    let bm = shared.bitmap.lock().await;
                    if let Ok(Some(mut persisted)) = self.storage.get_task(shared.task_id).await {
                        if let Some(ref mut med) = persisted.media {
                            med.location = updated;
                        }
                        persisted.bitmap = bm.clone();
                        persisted.updated_at_ms = now_unix_ms();
                        let _ = self.storage.upsert_task(&persisted).await;
                    }
                    continue;
                }
                Err(ProtocolError::FileReferenceExpired) => {
                    self.refresh_file_ref_single_flight(&shared, &writer, attempt_epoch, &cancel)
                        .await?;
                    if shared.total_size.load(Ordering::Acquire) != initial_total {
                        return Ok(());
                    }
                    continue;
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
                    self.handle_flood_wait(&shared, flood_dc, seconds, premium, &cancel)
                        .await?;
                    continue;
                }
                Err(ProtocolError::FloodWait { seconds, premium }) => {
                    flood_retries += 1;
                    if flood_retries > max_flood_retries {
                        return Err(EngineError::RateLimited { seconds, premium });
                    }
                    self.pool
                        .adaptive()
                        .on_rate_limit_or_error(effective_dc, true);
                    self.handle_flood_wait(&shared, effective_dc, seconds, premium, &cancel)
                        .await?;
                    continue;
                }
                Err(ProtocolError::SlowmodeWait { seconds }) => {
                    let until_ms = self.pool.cooldowns().record_slowmode(0, seconds);
                    self.pool.bus().emit(EngineEvent::RateLimitWait {
                        task_id: Some(shared.task_id),
                        dc_id: Some(effective_dc),
                        peer_id: None,
                        wait_seconds: seconds,
                        premium: false,
                        kind: crate::events::RateLimitKind::SlowmodeWait,
                        until_ms,
                    });
                    self.pool
                        .cooldowns()
                        .wait_slowmode_ready(0, Some(shared.task_id), &cancel, self.pool.bus())
                        .await?;
                    continue;
                }
                Err(ProtocolError::TransientDisconnect(msg)) => {
                    self.pool
                        .adaptive()
                        .on_rate_limit_or_error(effective_dc, false);
                    transient_retries += 1;
                    if transient_retries > shared.max_chunk_retries {
                        return Err(EngineError::Protocol(format!(
                            "chunk at offset {} failed after {} retries: {msg}",
                            spec.offset, shared.max_chunk_retries
                        )));
                    }
                    let backoff_ms = (50u64 << (transient_retries - 1).min(5)).min(2000);
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                        () = cancel.cancelled() => return Err(EngineError::Canceled),
                    }
                    continue;
                }
                Err(other) => return Err(EngineError::from(other)),
            }
        }
    }

    async fn refresh_file_ref_single_flight(
        &self,
        shared: &DownloadSharedState,
        writer: &BoundedDiskWriter,
        observed_epoch: u64,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let _guard = shared.refresh_lock.lock().await;
        if shared.refresh_epoch.load(Ordering::Acquire) != observed_epoch {
            return Ok(());
        }
        let count = shared.refresh_count.fetch_add(1, Ordering::AcqRel) + 1;
        if count > shared.max_file_ref_refreshes {
            return Err(EngineError::Protocol(format!(
                "file reference expired more than {} times",
                shared.max_file_ref_refreshes
            )));
        }

        let home_dc = self.pool.backend().home_dc();
        let max_flood_retries = shared.max_chunk_retries.max(3);
        let mut flood_attempts = 0u32;
        let refreshed = loop {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            self.pool
                .cooldowns()
                .wait_dc_ready(home_dc, Some(shared.task_id), cancel, self.pool.bus())
                .await?;
            let res = tokio::select! {
                r = self.pool.backend().refresh_file_reference(&shared.origin) => r,
                () = cancel.cancelled() => return Err(EngineError::Canceled),
            };
            match res {
                Ok(items) => break items,
                Err(ProtocolError::DcFloodWait {
                    dc_id: flood_dc,
                    seconds,
                    premium,
                }) => {
                    flood_attempts += 1;
                    if flood_attempts > max_flood_retries {
                        return Err(EngineError::RateLimited { seconds, premium });
                    }
                    self.pool.adaptive().on_rate_limit_or_error(flood_dc, true);
                    self.handle_flood_wait(shared, flood_dc, seconds, premium, cancel)
                        .await?;
                }
                Err(ProtocolError::FloodWait { seconds, premium }) => {
                    flood_attempts += 1;
                    if flood_attempts > max_flood_retries {
                        return Err(EngineError::RateLimited { seconds, premium });
                    }
                    self.pool.adaptive().on_rate_limit_or_error(home_dc, true);
                    self.handle_flood_wait(shared, home_dc, seconds, premium, cancel)
                        .await?;
                }
                Err(other) => return Err(EngineError::from(other)),
            }
        };
        let current_loc = shared.location.read().await.clone();
        let chosen = select_matching_media(&refreshed, &current_loc).ok_or_else(|| {
            EngineError::NotFound("refreshed origin returned no matching media".into())
        })?;

        *shared.location.write().await = chosen.location.clone();
        *shared.cdn_redirect.write().await = None;

        let old_total = shared.total_size.load(Ordering::Acquire);
        if let Some(new_total) = chosen.size
            && new_total != old_total
        {
            let _size_write = shared.size_epoch_lock.write().await;
            let header_crc = writer.set_total_size(new_total).await?;
            shared.total_size.store(new_total, Ordering::Release);
            let now_ms = now_unix_ms();
            let new_bm = ChunkBitmap::new(new_total);
            let replan = new_bm.missing_aligned_chunks(shared.part_size, shared.align)?;
            {
                let mut bm_guard = shared.bitmap.lock().await;
                let mut q_guard = shared.queue.lock().await;
                self.storage
                    .reset_bitmap(shared.task_id, new_total, now_ms)
                    .await?;
                if let Ok(Some(mut t)) = self.storage.get_task(shared.task_id).await {
                    if let Some(ref mut med) = t.media {
                        med.location = chosen.location.clone();
                        med.size = Some(new_total);
                    }
                    t.bitmap = new_bm.clone();
                    t.updated_at_ms = now_ms;
                    self.storage.upsert_task_with_crc(&t, header_crc).await?;
                }
                *bm_guard = new_bm;
                q_guard.clear();
                q_guard.extend(replan.into_iter().map(|spec| QueuedChunk {
                    spec,
                    force_master: false,
                }));
                shared
                    .total_chunks
                    .store((q_guard.len() as u64).max(1), Ordering::Release);
                shared.refresh_epoch.fetch_add(1, Ordering::Release);
            }
        } else {
            let bm = shared.bitmap.lock().await;
            if let Ok(Some(mut t)) = self.storage.get_task(shared.task_id).await {
                if let Some(ref mut med) = t.media {
                    med.location = chosen.location.clone();
                }
                t.bitmap = bm.clone();
                t.updated_at_ms = now_unix_ms();
                let _ = self.storage.upsert_task(&t).await;
            }
            shared.refresh_epoch.fetch_add(1, Ordering::Release);
        }

        self.pool.bus().emit(EngineEvent::LogNotice {
            level: NoticeLevel::Info,
            task_id: Some(shared.task_id),
            message: "refreshed expired file reference".to_string(),
        });
        Ok(())
    }

    async fn handle_flood_wait(
        &self,
        shared: &DownloadSharedState,
        dc_id: i32,
        seconds: u32,
        premium: bool,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let until_ms = self
            .pool
            .cooldowns()
            .record_dc_flood(dc_id, seconds, premium);
        {
            let _rl_guard = shared.rate_limit_lock.lock().await;
            let mut state_guard = shared.task_state.lock().await;
            if *state_guard == TransferState::Running {
                let now = now_unix_ms();
                if self
                    .storage
                    .update_task_state(
                        shared.task_id,
                        TransferState::WaitingRateLimit,
                        None,
                        Some(until_ms),
                        now,
                    )
                    .await
                    .is_ok()
                {
                    *state_guard = TransferState::WaitingRateLimit;
                    self.pool.bus().emit(EngineEvent::TaskStateChanged {
                        task_id: shared.task_id,
                        from: Some(TransferState::Running),
                        to: TransferState::WaitingRateLimit,
                        reason: Some(format!("flood wait {seconds}s (premium={premium})")),
                        at_ms: now,
                    });
                }
            }
        }

        self.pool
            .cooldowns()
            .wait_dc_ready(dc_id, Some(shared.task_id), cancel, self.pool.bus())
            .await?;

        {
            let _rl_guard = shared.rate_limit_lock.lock().await;
            let mut state_guard = shared.task_state.lock().await;
            if *state_guard == TransferState::WaitingRateLimit {
                let now = now_unix_ms();
                if self
                    .storage
                    .update_task_state(shared.task_id, TransferState::Running, None, None, now)
                    .await
                    .is_ok()
                {
                    *state_guard = TransferState::Running;
                    self.pool.bus().emit(EngineEvent::TaskStateChanged {
                        task_id: shared.task_id,
                        from: Some(TransferState::WaitingRateLimit),
                        to: TransferState::Running,
                        reason: None,
                        at_ms: now,
                    });
                }
            }
        }
        Ok(())
    }

    async fn emit_progress_snapshot(
        &self,
        shared: &DownloadSharedState,
        bytes_done: u64,
        state: TransferState,
        force: bool,
    ) {
        let total_bytes = shared.total_size.load(Ordering::Acquire);
        let elapsed_secs = shared.started_at.elapsed().as_secs_f64().max(0.001);
        let newly_downloaded = bytes_done.saturating_sub(shared.resumed_bytes);
        let bps = (newly_downloaded as f64 / elapsed_secs) as u64;
        let eta = (bps > 0 && bytes_done < total_bytes).then(|| (total_bytes - bytes_done) / bps);
        let dc_id = shared.location.read().await.dc_id();
        self.pool.bus().emit_progress(
            TaskProgressSnapshot {
                task_id: shared.task_id,
                namespace: shared.namespace.clone(),
                kind: TransferKind::Download,
                state,
                bytes_done,
                total_bytes,
                chunks_done: shared.chunks_done.load(Ordering::Acquire),
                total_chunks: shared.total_chunks.load(Ordering::Acquire),
                bytes_per_sec: bps,
                eta_seconds: eta,
                active_workers: shared.active_workers.load(Ordering::Acquire) as usize,
                target_workers: self
                    .pool
                    .adaptive()
                    .target_workers(dc_id, self.config.app.threads),
                updated_at_ms: now_unix_ms(),
            },
            force,
        );
    }
}
