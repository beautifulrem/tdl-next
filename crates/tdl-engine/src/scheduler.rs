use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tdl_core::{
    ChunkAlign, ChunkBitmap, ChunkSpec, MediaDescriptor, Namespace, ONE_MIB, TransferId,
    TransferKind, TransferState, TransferTask, validate_download_chunk, validate_upload_part,
};
use tdl_protocol::{
    CdnRedirectInfo, FileLocation, MAX_DOWNLOAD_CHUNK_SIZE, MAX_UPLOAD_PART_SIZE, MediaLanePurpose,
    MediaSummary, ProtocolError, UploadedFileDescriptor, should_use_big_file,
};
use tdl_storage::{StorageHandle, TransferHistoryEntry};
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinSet;

use crate::cancel::CancelToken;
use crate::config::EngineConfig;
use crate::disk::{BoundedDiskReader, BoundedDiskWriter, StagingPaths, resolve_download_paths};
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel, TaskProgressSnapshot};
use crate::pool::DcPoolCoordinator;
use crate::takeout::TakeoutLease;

/// Kernel download execution request.
#[derive(Debug, Clone)]
pub struct KernelDownloadRequest {
    pub task_id: Option<TransferId>,
    pub namespace: Namespace,
    pub media: MediaDescriptor,
    pub base_dir: PathBuf,
    pub relative_path: PathBuf,
    pub create_base_dir: bool,
    pub overwrite: bool,
    pub restart: bool,
    pub pause_on_cancel: bool,
    pub takeout: Option<Arc<TakeoutLease>>,
}

/// Result returned on successful download completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelDownloadResult {
    pub task_id: TransferId,
    pub destination: PathBuf,
    pub total_bytes: u64,
    pub resumed_bytes: u64,
    pub mtime: Option<i32>,
}

/// Kernel chunked upload execution request.
#[derive(Debug, Clone)]
pub struct KernelUploadRequest {
    pub task_id: Option<TransferId>,
    pub namespace: Namespace,
    pub source_path: PathBuf,
    pub upload_name: String,
    pub mime_type: String,
    pub is_photo: bool,
    pub caption: String,
    pub restart: bool,
}

/// Result returned on successful chunked upload completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedFileHandle {
    pub task_id: TransferId,
    pub descriptor: UploadedFileDescriptor,
    pub total_bytes: u64,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct UploadResumeState {
    file_id: i64,
    part_size: i32,
    #[serde(default)]
    mtime_secs: Option<i64>,
}

/// Stateless transfer execution kernel coordinating chunk planning, DC lanes,
/// adaptive concurrency, error recovery, disk I/O, and SQLite persistence.
#[derive(Debug, Clone)]
pub struct TransferKernel {
    config: EngineConfig,
    storage: StorageHandle,
    pool: Arc<DcPoolCoordinator>,
}

impl TransferKernel {
    /// Creates a new [`TransferKernel`].
    pub fn new(config: EngineConfig, storage: StorageHandle, pool: Arc<DcPoolCoordinator>) -> Self {
        Self {
            config,
            storage,
            pool,
        }
    }

    /// Executes a chunked download (known-size parallel or unknown-size streaming) with
    /// crash-consistent `.part` staging, `ChunkBitmap` persistence, and atomic rename.
    pub async fn execute_download(
        &self,
        req: KernelDownloadRequest,
        cancel: CancelToken,
    ) -> Result<KernelDownloadResult, EngineError> {
        let _transfer_lock = crate::engine::acquire_shared_transfer_lock(
            crate::engine::transfer_lock_path(&self.storage, &self.config),
        )
        .await?;
        let now_ms = now_unix_ms();
        let initial_id = req.task_id.unwrap_or_default();
        let paths = resolve_download_paths(
            &req.base_dir,
            &req.relative_path,
            initial_id,
            req.create_base_dir,
        )?;

        if !req.overwrite && paths.final_path.as_path().exists() {
            return Err(EngineError::InvalidInput(format!(
                "destination '{}' already exists and overwrite is disabled",
                paths.final_path.as_path().display()
            )));
        }

        let mut task = self
            .init_or_resume_download_task(&req, initial_id, &paths, now_ms)
            .await?;
        let task_id = task.id;
        let known_total = req.media.size;

        self.pool.bus().emit(EngineEvent::TaskAdded {
            task_id,
            namespace: req.namespace.clone(),
            kind: TransferKind::Download,
            total_bytes: known_total.unwrap_or(0),
            destination: Some(paths.final_path.as_path().to_path_buf()),
        });

        if cancel.is_cancelled() {
            return self
                .handle_download_cancel(&mut task, req.pause_on_cancel)
                .await;
        }

        let _slot = match self.pool.acquire_task_slot(known_total, &cancel).await {
            Ok(slot) => slot,
            Err(EngineError::Canceled) => {
                return self
                    .handle_download_cancel(&mut task, req.pause_on_cancel)
                    .await;
            }
            Err(err) => {
                let _ = self.mark_task_failed(&mut task, &err.to_string()).await;
                return Err(err);
            }
        };

        self.transition_to_running(&mut task).await?;

        let started = Instant::now();
        let outcome = match known_total {
            Some(total_size) => {
                self.run_known_size_download(&req, &mut task, &paths, total_size, &cancel)
                    .await
            }
            None => {
                self.run_unknown_size_download(&req, &mut task, &paths, &cancel)
                    .await
            }
        };

        match outcome {
            Ok(res) => {
                let elapsed_ms = started.elapsed().as_millis() as i64;
                let completed_at = now_unix_ms();
                if task.state != TransferState::Completed {
                    let _updated = self
                        .storage
                        .update_task_state(
                            task_id,
                            TransferState::Completed,
                            None,
                            None,
                            completed_at,
                        )
                        .await?;
                    self.pool.bus().emit(EngineEvent::TaskStateChanged {
                        task_id,
                        from: Some(TransferState::Running),
                        to: TransferState::Completed,
                        reason: None,
                        at_ms: completed_at,
                    });
                }
                let _ = self
                    .storage
                    .record_history(TransferHistoryEntry {
                        id: 0,
                        task_id,
                        namespace: req.namespace,
                        kind: TransferKind::Download,
                        final_state: TransferState::Completed,
                        destination: Some(res.destination.clone()),
                        total_bytes: res.total_bytes,
                        duration_ms: elapsed_ms,
                        completed_at_ms: completed_at,
                        error_summary: None,
                    })
                    .await;
                Ok(res)
            }
            Err(EngineError::Canceled) => {
                self.handle_download_cancel(&mut task, req.pause_on_cancel)
                    .await
            }
            Err(err) => {
                let _ = self.mark_task_failed(&mut task, &err.to_string()).await;
                self.pool.bus().emit(EngineEvent::Error {
                    task_id: Some(task_id),
                    message: err.to_string(),
                    retryable: err.is_retryable(),
                });
                Err(err)
            }
        }
    }

    async fn init_or_resume_download_task(
        &self,
        req: &KernelDownloadRequest,
        initial_id: TransferId,
        paths: &StagingPaths,
        now_ms: i64,
    ) -> Result<TransferTask, EngineError> {
        let known_size = req.media.size.unwrap_or(0);
        if let Some(existing_id) = req.task_id
            && !req.restart
            && let Some(mut existing) = self.storage.get_task(existing_id).await?
        {
            if existing.kind != TransferKind::Download {
                return Err(EngineError::InvalidInput(format!(
                    "task {existing_id} is not a download task"
                )));
            }
            if existing.state.is_terminal() {
                return Err(EngineError::InvalidState(existing_id, existing.state));
            }
            let (stored_bm, stored_crc) = self
                .storage
                .get_bitmap_with_crc(existing_id)
                .await?
                .unwrap_or_else(|| (existing.bitmap.clone(), None));

            let valid_part = validate_existing_part_for_resume(
                paths.part_path.as_path(),
                known_size,
                &stored_bm,
                stored_crc,
            );

            existing.media = Some(req.media.clone());
            existing.destination = Some(paths.final_path.as_path().to_path_buf());
            existing.staging_path = Some(paths.part_path.as_path().to_path_buf());
            existing.updated_at_ms = now_ms;

            if valid_part && stored_bm.total_size() == known_size && known_size > 0 {
                existing.bitmap = stored_bm;
                self.storage
                    .upsert_task_with_crc(&existing, stored_crc)
                    .await?;
            } else {
                existing.bitmap = ChunkBitmap::new(known_size);
                self.storage.upsert_task(&existing).await?;
                self.storage
                    .reset_bitmap(existing_id, known_size, now_ms)
                    .await?;
            }
            return Ok(existing);
        }

        let mut task = TransferTask::new(
            req.namespace.clone(),
            TransferKind::Download,
            known_size,
            now_ms,
        );
        task.id = initial_id;
        task.media = Some(req.media.clone());
        task.destination = Some(paths.final_path.as_path().to_path_buf());
        task.staging_path = Some(paths.part_path.as_path().to_path_buf());
        self.storage.upsert_task(&task).await?;
        if req.restart {
            self.storage
                .reset_bitmap(task.id, known_size, now_ms)
                .await?;
        }
        Ok(task)
    }

    async fn run_known_size_download(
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
                // Queue empty but bitmap incomplete shouldn't happen unless size grew; replan.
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
                            // Total file size changed while this request was in flight;
                            // discard stale chunk and let the replanned queue run.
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

                        let written_len = chunk.bytes.len() as u64;
                        let write_offset = chunk.offset;
                        let crc_opt = writer
                            .write_chunk(write_offset, Bytes::from(chunk.bytes))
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

                        // Handle HashCoverage::Partial (CDN returned verified prefix shorter than spec.limit).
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

    async fn run_unknown_size_download(
        &self,
        req: &KernelDownloadRequest,
        task: &mut TransferTask,
        paths: &StagingPaths,
        cancel: &CancelToken,
    ) -> Result<KernelDownloadResult, EngineError> {
        let mut writer_opt = Some(
            BoundedDiskWriter::open(paths.clone(), 0, false, &self.config.disk).await?,
        );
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
                        let write_off = chunk.offset;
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
                                            reason: Some(format!(
                                                "flood wait {seconds}s (premium={premium})"
                                            )),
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
                                        .update_task_state(
                                            task.id,
                                            TransferState::Running,
                                            None,
                                            None,
                                            now,
                                        )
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
                            }
                            Err(ProtocolError::FloodWait { seconds, premium }) => {
                                refresh_floods += 1;
                                if refresh_floods > max_flood_retries {
                                    return Err(EngineError::RateLimited { seconds, premium });
                                }
                                self.pool.adaptive().on_rate_limit_or_error(home_dc, true);
                                let until_ms = self
                                    .pool
                                    .cooldowns()
                                    .record_dc_flood(home_dc, seconds, premium);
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
                                            reason: Some(format!(
                                                "flood wait {seconds}s (premium={premium})"
                                            )),
                                            at_ms: now,
                                        });
                                    }
                                }
                                self.pool
                                    .cooldowns()
                                    .wait_dc_ready(home_dc, Some(task.id), cancel, self.pool.bus())
                                    .await?;
                                if task.state == TransferState::WaitingRateLimit {
                                    let now = now_unix_ms();
                                    if let Ok(updated) = self
                                        .storage
                                        .update_task_state(
                                            task.id,
                                            TransferState::Running,
                                            None,
                                            None,
                                            now,
                                        )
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
                }
                Err(ProtocolError::FloodWait { seconds, premium }) => {
                    flood_retries += 1;
                    if flood_retries > max_flood_retries {
                        return Err(EngineError::RateLimited { seconds, premium });
                    }
                    self.pool
                        .adaptive()
                        .on_rate_limit_or_error(effective_dc, true);
                    let until_ms =
                        self.pool
                            .cooldowns()
                            .record_dc_flood(effective_dc, seconds, premium);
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
                        .wait_dc_ready(effective_dc, Some(task.id), cancel, self.pool.bus())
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

    /// Executes a streaming chunked upload (`upload.saveFilePart` / `saveBigFilePart`)
    /// without buffering the entire file in memory, persisting chunk progress in `StorageHandle`.
    pub async fn execute_upload(
        &self,
        req: KernelUploadRequest,
        cancel: CancelToken,
    ) -> Result<UploadedFileHandle, EngineError> {
        let _transfer_lock = crate::engine::acquire_shared_transfer_lock(
            crate::engine::transfer_lock_path(&self.storage, &self.config),
        )
        .await?;
        let src_path = req.source_path.clone();
        let meta = tokio::task::spawn_blocking(move || std::fs::symlink_metadata(&src_path))
            .await
            .map_err(|e| EngineError::Io(format!("stat upload file failed: {e}")))?
            .map_err(|e| {
                EngineError::from_io_with_path(req.source_path.display().to_string(), e)
            })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(EngineError::UnsafePath(format!(
                "upload source '{}' must be a regular non-symlink file",
                req.source_path.display()
            )));
        }
        let total_size = meta.len();
        if total_size == 0 {
            return Err(EngineError::InvalidInput(
                "cannot upload empty 0-byte file".to_string(),
            ));
        }
        let src_mtime_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);

        let now_ms = now_unix_ms();
        let mut part_size = self.config.app.part_size.clamp(1024, MAX_UPLOAD_PART_SIZE);
        if validate_upload_part(part_size, false).is_err() {
            part_size = MAX_UPLOAD_PART_SIZE;
        }
        let is_big = should_use_big_file(total_size);

        let initial_id = req.task_id.unwrap_or_default();
        let meta_key = format!("upload_state:{initial_id}");

        let (mut task, file_id, effective_part_size) = if let Some(existing_id) = req.task_id
            && !req.restart
            && let Some(mut existing) = self.storage.get_task(existing_id).await?
        {
            if existing.kind != TransferKind::Upload {
                return Err(EngineError::InvalidInput(format!(
                    "task {existing_id} is not an upload task"
                )));
            }
            if existing.state.is_terminal() {
                return Err(EngineError::InvalidState(existing_id, existing.state));
            }
            let saved_state = self
                .storage
                .get_app_metadata(&meta_key)
                .await?
                .and_then(|raw| serde_json::from_str::<UploadResumeState>(&raw).ok());

            let (fid, psize) = match saved_state {
                Some(st)
                    if existing.bitmap.total_size() == total_size
                        && st.mtime_secs.is_none_or(|m| Some(m) == src_mtime_secs) =>
                {
                    (st.file_id, st.part_size)
                }
                _ => {
                    let fid = random_positive_i64()?;
                    let st = UploadResumeState {
                        file_id: fid,
                        part_size,
                        mtime_secs: src_mtime_secs,
                    };
                    let json =
                        serde_json::to_string(&st).map_err(|e| EngineError::Io(e.to_string()))?;
                    self.storage
                        .save_app_metadata(&meta_key, &json, now_ms)
                        .await?;
                    existing.bitmap = ChunkBitmap::new(total_size);
                    self.storage.upsert_task(&existing).await?;
                    self.storage
                        .reset_bitmap(existing_id, total_size, now_ms)
                        .await?;
                    (fid, part_size)
                }
            };
            (existing, fid, psize)
        } else {
            let fid = random_positive_i64()?;
            let mut t = TransferTask::new(
                req.namespace.clone(),
                TransferKind::Upload,
                total_size,
                now_ms,
            );
            t.id = initial_id;
            t.destination = Some(req.source_path.clone());
            self.storage.upsert_task(&t).await?;
            let st = UploadResumeState {
                file_id: fid,
                part_size,
                mtime_secs: src_mtime_secs,
            };
            let json = serde_json::to_string(&st).map_err(|e| EngineError::Io(e.to_string()))?;
            self.storage
                .save_app_metadata(&meta_key, &json, now_ms)
                .await?;
            (t, fid, part_size)
        };

        let task_id = task.id;
        self.pool.bus().emit(EngineEvent::TaskAdded {
            task_id,
            namespace: req.namespace.clone(),
            kind: TransferKind::Upload,
            total_bytes: total_size,
            destination: Some(req.source_path.clone()),
        });

        let _slot = match self.pool.acquire_task_slot(Some(total_size), &cancel).await {
            Ok(slot) => slot,
            Err(EngineError::Canceled) => {
                return self.handle_upload_cancel(&mut task).await;
            }
            Err(err) => {
                let _ = self.mark_task_failed(&mut task, &err.to_string()).await;
                return Err(err);
            }
        };

        self.transition_to_running(&mut task).await?;

        let total_parts_u64 = total_size.div_ceil(effective_part_size as u64);
        let total_parts = i32::try_from(total_parts_u64)
            .map_err(|_| EngineError::InvalidInput("upload exceeds maximum part count".into()))?;

        let mut pending_parts: VecDeque<(i32, u64, usize)> = VecDeque::new();
        for idx in 0..total_parts {
            let off = (idx as u64) * (effective_part_size as u64);
            let len = ((total_size - off).min(effective_part_size as u64)) as usize;
            if !task.bitmap.contains_range(off, len as u64) {
                pending_parts.push_back((idx, off, len));
            }
        }

        let source_file = BoundedDiskReader::open_checked(&req.source_path)?;
        let upload_shared = Arc::new(UploadSharedState {
            task_id,
            namespace: req.namespace.clone(),
            source_path: req.source_path.clone(),
            source_file,
            file_id,
            total_parts,
            is_big,
            total_size,
            bitmap: Mutex::new(task.bitmap.clone()),
            queue: Mutex::new(pending_parts),
            chunks_done: AtomicU64::new(0),
            total_chunks: AtomicU64::new(total_parts_u64),
            active_workers: AtomicU64::new(0),
            started_at: Instant::now(),
            max_chunk_retries: self.config.max_chunk_retries,
        });

        let home_dc = self.pool.backend().home_dc();
        let mut workers = JoinSet::new();
        let mut first_err: Option<EngineError> = None;

        loop {
            if cancel.is_cancelled() {
                first_err = Some(EngineError::Canceled);
                break;
            }
            let desired = self
                .pool
                .adaptive()
                .target_workers(home_dc, self.config.app.threads);
            while workers.len() < desired {
                let next_part = {
                    let mut q = upload_shared.queue.lock().await;
                    q.pop_front()
                };
                let Some((part_idx, off, len)) = next_part else {
                    break;
                };
                let kernel = self.clone();
                let us = Arc::clone(&upload_shared);
                let c = cancel.child_token();
                workers.spawn(async move {
                    kernel
                        .process_upload_part(us, home_dc, part_idx, off, len, c)
                        .await
                });
            }

            if workers.is_empty() {
                break;
            }

            tokio::select! {
                Some(res) = workers.join_next() => {
                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            first_err = Some(err);
                            break;
                        }
                        Err(join_err) => {
                            first_err = Some(EngineError::Io(format!("upload worker panicked: {join_err}")));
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
            let _ = self.storage.flush().await;
            if err.is_canceled() {
                return self.handle_upload_cancel(&mut task).await;
            }
            let _ = self.mark_task_failed(&mut task, &err.to_string()).await;
            self.pool.bus().emit(EngineEvent::Error {
                task_id: Some(task_id),
                message: err.to_string(),
                retryable: err.is_retryable(),
            });
            return Err(err);
        }

        let md5_checksum = if is_big {
            String::new()
        } else {
            BoundedDiskReader::stream_md5_hex(&req.source_path).await?
        };

        let completed_at = now_unix_ms();
        let _ = self
            .storage
            .save_app_metadata(&meta_key, "null", completed_at)
            .await;
        self.storage.flush().await?;
        let _ = self
            .storage
            .update_task_state(task_id, TransferState::Completed, None, None, completed_at)
            .await?;
        let elapsed_secs = upload_shared.started_at.elapsed().as_secs_f64().max(0.001);
        let bps = (total_size as f64 / elapsed_secs) as u64;
        self.pool.bus().emit_progress(
            TaskProgressSnapshot {
                task_id,
                namespace: req.namespace.clone(),
                kind: TransferKind::Upload,
                state: TransferState::Completed,
                bytes_done: total_size,
                total_bytes: total_size,
                chunks_done: total_parts_u64,
                total_chunks: total_parts_u64.max(1),
                bytes_per_sec: bps,
                eta_seconds: Some(0),
                active_workers: 0,
                target_workers: self
                    .pool
                    .adaptive()
                    .target_workers(home_dc, self.config.app.threads),
                updated_at_ms: completed_at,
            },
            true,
        );
        self.pool.bus().emit(EngineEvent::TaskStateChanged {
            task_id,
            from: Some(TransferState::Running),
            to: TransferState::Completed,
            reason: None,
            at_ms: completed_at,
        });
        let _ = self
            .storage
            .record_history(TransferHistoryEntry {
                id: 0,
                task_id,
                namespace: req.namespace,
                kind: TransferKind::Upload,
                final_state: TransferState::Completed,
                destination: Some(req.source_path),
                total_bytes: total_size,
                duration_ms: upload_shared.started_at.elapsed().as_millis() as i64,
                completed_at_ms: completed_at,
                error_summary: None,
            })
            .await;

        Ok(UploadedFileHandle {
            task_id,
            descriptor: UploadedFileDescriptor {
                file_id,
                parts: total_parts,
                name: req.upload_name,
                md5_checksum,
                is_big,
                mime_type: req.mime_type,
                is_photo: req.is_photo,
                caption: req.caption,
                caption_entities: Vec::new(),
                thumb: None,
                video_meta: None,
                nosound_video: false,
                audio_meta: None,
                force_file: false,
            },
            total_bytes: total_size,
        })
    }

    async fn process_upload_part(
        &self,
        shared: Arc<UploadSharedState>,
        dc_id: i32,
        part_index: i32,
        offset: u64,
        len: usize,
        cancel: CancelToken,
    ) -> Result<(), EngineError> {
        shared.active_workers.fetch_add(1, Ordering::AcqRel);
        let _guard = ActiveWorkerGuard(&shared.active_workers);

        let mut bytes_opt = Some(
            BoundedDiskReader::read_part_at_file(
                Arc::clone(&shared.source_file),
                shared.source_path.clone(),
                offset,
                len,
            )
            .await?,
        );
        let mut retries = 0u32;
        let mut flood_retries = 0u32;
        let max_flood_retries = shared.max_chunk_retries.max(3);

        loop {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let payload = match bytes_opt.take() {
                Some(b) => b,
                None => {
                    BoundedDiskReader::read_part_at_file(
                        Arc::clone(&shared.source_file),
                        shared.source_path.clone(),
                        offset,
                        len,
                    )
                    .await?
                }
            };
            let started = Instant::now();
            let res = match self
                .pool
                .acquire_media_lane_proto(
                    dc_id,
                    MediaLanePurpose::Upload,
                    Some(shared.task_id),
                    &cancel,
                )
                .await?
            {
                Ok(lease) => {
                    if shared.is_big {
                        tokio::select! {
                            r = self.pool.media_pool().save_big_file_part(
                                &lease,
                                shared.file_id,
                                part_index,
                                shared.total_parts,
                                payload,
                            ) => r,
                            () = cancel.cancelled() => return Err(EngineError::Canceled),
                        }
                    } else {
                        tokio::select! {
                            r = self.pool.media_pool().save_file_part(
                                &lease,
                                shared.file_id,
                                part_index,
                                payload,
                            ) => r,
                            () = cancel.cancelled() => return Err(EngineError::Canceled),
                        }
                    }
                }
                Err(proto_err) => Err(proto_err),
            };

            match res {
                Ok(()) => {
                    self.pool
                        .adaptive()
                        .on_chunk_success(dc_id, started.elapsed(), len);
                    let now_ms = now_unix_ms();
                    self.storage
                        .mark_chunk_done(
                            shared.task_id,
                            shared.total_size,
                            offset,
                            len as u64,
                            None,
                            now_ms,
                        )
                        .await?;
                    let bytes_done = {
                        let mut bm = shared.bitmap.lock().await;
                        bm.mark_range_done(offset, len as u64)?;
                        bm.completed_bytes()
                    };
                    let done_chunks = shared.chunks_done.fetch_add(1, Ordering::Relaxed) + 1;
                    let elapsed = shared.started_at.elapsed().as_secs_f64().max(0.001);
                    let bps = (bytes_done as f64 / elapsed) as u64;
                    self.pool.bus().emit_progress(
                        TaskProgressSnapshot {
                            task_id: shared.task_id,
                            namespace: shared.namespace.clone(),
                            kind: TransferKind::Upload,
                            state: TransferState::Running,
                            bytes_done,
                            total_bytes: shared.total_size,
                            chunks_done: done_chunks,
                            total_chunks: shared.total_chunks.load(Ordering::Acquire),
                            bytes_per_sec: bps,
                            eta_seconds: (bps > 0)
                                .then(|| shared.total_size.saturating_sub(bytes_done) / bps),
                            active_workers: shared.active_workers.load(Ordering::Acquire) as usize,
                            target_workers: self
                                .pool
                                .adaptive()
                                .target_workers(dc_id, self.config.app.threads),
                            updated_at_ms: now_ms,
                        },
                        false,
                    );
                    return Ok(());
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
                    self.pool
                        .cooldowns()
                        .record_dc_flood(flood_dc, seconds, premium);
                    self.pool
                        .cooldowns()
                        .wait_dc_ready(flood_dc, Some(shared.task_id), &cancel, self.pool.bus())
                        .await?;
                }
                Err(ProtocolError::FloodWait { seconds, premium }) => {
                    flood_retries += 1;
                    if flood_retries > max_flood_retries {
                        return Err(EngineError::RateLimited { seconds, premium });
                    }
                    self.pool.adaptive().on_rate_limit_or_error(dc_id, true);
                    self.pool
                        .cooldowns()
                        .record_dc_flood(dc_id, seconds, premium);
                    self.pool
                        .cooldowns()
                        .wait_dc_ready(dc_id, Some(shared.task_id), &cancel, self.pool.bus())
                        .await?;
                }
                Err(ProtocolError::TransientDisconnect(msg)) => {
                    self.pool.adaptive().on_rate_limit_or_error(dc_id, false);
                    retries += 1;
                    if retries > shared.max_chunk_retries {
                        return Err(EngineError::Protocol(format!(
                            "upload part {part_index} failed after {} retries: {msg}",
                            shared.max_chunk_retries
                        )));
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

    async fn transition_to_running(&self, task: &mut TransferTask) -> Result<(), EngineError> {
        let now_ms = now_unix_ms();
        let prev = task.state;
        if prev == TransferState::Running {
            return Ok(());
        }
        if prev == TransferState::Failed {
            *task = self
                .storage
                .update_task_state(task.id, TransferState::Queued, None, None, now_ms)
                .await?;
        }
        *task = self
            .storage
            .update_task_state(task.id, TransferState::Running, None, None, now_ms)
            .await?;
        self.pool.bus().emit(EngineEvent::TaskStateChanged {
            task_id: task.id,
            from: Some(prev),
            to: TransferState::Running,
            reason: None,
            at_ms: now_ms,
        });
        Ok(())
    }

    async fn handle_download_cancel(
        &self,
        task: &mut TransferTask,
        pause_on_cancel: bool,
    ) -> Result<KernelDownloadResult, EngineError> {
        let target = if pause_on_cancel {
            TransferState::Paused
        } else {
            TransferState::Canceled
        };
        let now_ms = now_unix_ms();
        let prev = task.state;
        if !prev.is_terminal()
            && prev != target
            && let Ok(updated) = self
                .storage
                .update_task_state(
                    task.id,
                    target,
                    Some(if pause_on_cancel {
                        "paused by cancellation".to_string()
                    } else {
                        "canceled".to_string()
                    }),
                    None,
                    now_ms,
                )
                .await
        {
            *task = updated;
            self.pool.bus().emit(EngineEvent::TaskStateChanged {
                task_id: task.id,
                from: Some(prev),
                to: target,
                reason: Some("canceled".to_string()),
                at_ms: now_ms,
            });
        }
        Err(EngineError::Canceled)
    }

    async fn handle_upload_cancel<T>(&self, task: &mut TransferTask) -> Result<T, EngineError> {
        let now_ms = now_unix_ms();
        let prev = task.state;
        if !prev.is_terminal()
            && prev != TransferState::Paused
            && let Ok(updated) = self
                .storage
                .update_task_state(
                    task.id,
                    TransferState::Paused,
                    Some("paused by cancellation".to_string()),
                    None,
                    now_ms,
                )
                .await
        {
            *task = updated;
            self.pool.bus().emit(EngineEvent::TaskStateChanged {
                task_id: task.id,
                from: Some(prev),
                to: TransferState::Paused,
                reason: Some("canceled".to_string()),
                at_ms: now_ms,
            });
        }
        Err(EngineError::Canceled)
    }

    async fn mark_task_failed(
        &self,
        task: &mut TransferTask,
        reason: &str,
    ) -> Result<(), EngineError> {
        let now_ms = now_unix_ms();
        let prev = task.state;
        if prev.is_terminal() || prev == TransferState::Failed {
            return Ok(());
        }
        if prev == TransferState::Paused {
            let _ = self
                .storage
                .update_task_state(task.id, TransferState::Queued, None, None, now_ms)
                .await;
        }
        let updated = self
            .storage
            .update_task_state(
                task.id,
                TransferState::Failed,
                Some(reason.to_string()),
                None,
                now_ms,
            )
            .await?;
        *task = updated;
        self.pool.bus().emit(EngineEvent::TaskStateChanged {
            task_id: task.id,
            from: Some(prev),
            to: TransferState::Failed,
            reason: Some(reason.to_string()),
            at_ms: now_ms,
        });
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

#[derive(Debug, Clone, Copy)]
struct QueuedChunk {
    spec: ChunkSpec,
    force_master: bool,
}

fn clamp_unknown_size_limit(
    offset: u64,
    part_size: i32,
    precise: bool,
) -> Result<i32, EngineError> {
    let align = if precise { 1024u64 } else { 4096u64 };
    let max_in_mib = ONE_MIB - (offset % ONE_MIB);
    let cap = (part_size as u64).min(MAX_DOWNLOAD_CHUNK_SIZE as u64);
    let cand = if precise {
        ((cap.min(max_in_mib) / align) * align).max(align)
    } else {
        let mut p = ONE_MIB;
        while p > cap || p > max_in_mib {
            p /= 2;
        }
        p.max(align)
    };
    let lim = cand as i32;
    validate_download_chunk(offset, lim, precise)?;
    Ok(lim)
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

struct UploadSharedState {
    task_id: TransferId,
    namespace: Namespace,
    source_path: PathBuf,
    source_file: Arc<std::fs::File>,
    file_id: i64,
    total_parts: i32,
    is_big: bool,
    total_size: u64,
    bitmap: Mutex<ChunkBitmap>,
    queue: Mutex<VecDeque<(i32, u64, usize)>>,
    chunks_done: AtomicU64,
    total_chunks: AtomicU64,
    active_workers: AtomicU64,
    started_at: Instant,
    max_chunk_retries: u32,
}

struct ActiveWorkerGuard<'a>(&'a AtomicU64);

impl Drop for ActiveWorkerGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Plans strictly protocol-compliant chunks covering `[gap_start, gap_end)`.
pub fn plan_gap_chunks(
    gap_start: u64,
    gap_end: u64,
    part_size: i32,
    align: ChunkAlign,
) -> Result<Vec<ChunkSpec>, EngineError> {
    if gap_start >= gap_end {
        return Ok(Vec::new());
    }
    let mut tmp = ChunkBitmap::new(gap_end);
    if gap_start > 0 {
        tmp.mark_range_done(0, gap_start)?;
    }
    let specs = tmp.missing_aligned_chunks(part_size, align)?;
    for s in &specs {
        validate_download_chunk(s.offset, s.limit, s.precise)?;
    }
    Ok(specs)
}

fn validate_existing_part_for_resume(
    part_path: &std::path::Path,
    expected_total_size: u64,
    bitmap: &ChunkBitmap,
    expected_crc: Option<u32>,
) -> bool {
    if bitmap.completed_bytes() == 0 {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(part_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let disk_len = meta.len();
    let max_recorded_end = bitmap.ranges().last().map(|r| r.end).unwrap_or(0);
    if (expected_total_size > 0 && disk_len > expected_total_size) || disk_len < max_recorded_end {
        return false;
    }
    let header_len = 4096u64.min(bitmap.total_size());
    if header_len > 0 && bitmap.contains_range(0, header_len) {
        let Some(crc) = expected_crc else {
            return false;
        };
        use std::io::Read as _;
        let Ok(mut f) = std::fs::File::open(part_path) else {
            return false;
        };
        let mut buf = vec![0u8; header_len as usize];
        if f.read_exact(&mut buf).is_err() {
            return false;
        }
        if tdl_storage::compute_part_header_crc32(&buf) != crc {
            return false;
        }
    }
    true
}

pub(crate) fn select_matching_media(
    items: &[MediaSummary],
    current: &FileLocation,
) -> Option<MediaSummary> {
    match current {
        FileLocation::Document { id, .. } => items
            .iter()
            .find(|m| matches!(m.location, FileLocation::Document { id: mid, .. } if mid == *id))
            .cloned(),
        FileLocation::Photo { id, .. } => items
            .iter()
            .find(|m| matches!(m.location, FileLocation::Photo { id: mid, .. } if mid == *id))
            .cloned(),
        FileLocation::PeerPhoto { peer, .. } => items
            .iter()
            .find(|m| {
                matches!(
                    &m.location,
                    FileLocation::PeerPhoto { peer: mp, .. } if mp.id == peer.id && mp.kind == peer.kind
                )
            })
            .cloned(),
    }
}

fn random_positive_i64() -> Result<i64, EngineError> {
    let mut buf = [0u8; 8];
    let mut attempts = 0;
    loop {
        attempts += 1;
        // Mix UUID v4 randomness (no extra getrandom dep needed in tdl-engine).
        let u = uuid::Uuid::new_v4();
        buf.copy_from_slice(&u.as_bytes()[..8]);
        let val = i64::from_le_bytes(buf) & i64::MAX;
        if val > 0 || attempts > 8 {
            return Ok(val.max(1));
        }
    }
}

pub(crate) fn now_unix_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}
