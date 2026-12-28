use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};
use tdl_core::{ChunkBitmap, Namespace, TransferId, TransferKind, TransferState, TransferTask};
use tdl_protocol::{ProtocolError, UploadedFileDescriptor};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use super::retry::{FloodHandler, backoff_transient_disconnect};
use super::{
    ActiveWorkerGuard, ClaimRequest, KernelUploadRequest, TransferKernel, UploadedFileHandle,
};
use crate::CancelToken;
use crate::disk::{open_regular_file, read_part_at_file, stream_md5_hex};
use crate::engine::{ClaimTracker, TaskControl};
use crate::error::EngineError;
use crate::events::TaskProgressSnapshot;

mod checks;
mod resume;
pub(crate) use checks::{UploadChecks, select_upload_part_size};

struct UploadSharedState {
    task_id: TransferId,
    namespace: Namespace,
    source_path: PathBuf,
    source_file: Arc<std::fs::File>,
    plan: UploadPlan,
    /// Bytes sent so far, including `resumed_bytes`; parts never overlap.
    bytes_done: AtomicU64,
    chunks_done: AtomicU64,
    active_workers: AtomicU64,
    started_at: Instant,
    /// Bytes already present in the bitmap when this upload started; excluded from the
    /// reported rate so resumed uploads do not inflate it.
    resumed_bytes: u64,
    task_state: Mutex<TransferState>,
    checks: UploadChecks,
}

struct OpenedUploadSource {
    source_file: Arc<std::fs::File>,
    source_modified: Option<std::time::SystemTime>,
    total_size: u64,
}

#[derive(Clone, Copy)]
struct UploadPlan {
    is_big: bool,
    file_id: i64,
    part_size: i32,
    total_parts: i32,
}

impl UploadPlan {
    fn pending_parts(&self, bitmap: &ChunkBitmap, total_size: u64) -> VecDeque<(i32, u64, usize)> {
        (0..self.total_parts)
            .filter_map(|idx| {
                let off = (idx as u64) * (self.part_size as u64);
                let len = ((total_size - off).min(self.part_size as u64)) as usize;
                (!bitmap.contains_range(off, len as u64)).then_some((idx, off, len))
            })
            .collect()
    }

    fn into_handle(
        self,
        req: KernelUploadRequest,
        task_id: TransferId,
        md5_checksum: String,
        total_size: u64,
    ) -> UploadedFileHandle {
        UploadedFileHandle {
            task_id,
            descriptor: UploadedFileDescriptor {
                file_id: self.file_id,
                parts: self.total_parts,
                name: req.upload_name,
                md5_checksum,
                is_big: self.is_big,
                mime_type: req.mime_type,
                is_photo: req.is_photo,
                caption: req.caption,
                caption_entities: Vec::new(),
                thumb: None,
                video_meta: None,
                audio_meta: None,
                force_file: false,
            },
            total_bytes: total_size,
        }
    }
}

impl UploadSharedState {
    fn new(
        task: &TransferTask,
        req: &KernelUploadRequest,
        source_file: Arc<std::fs::File>,
        plan: UploadPlan,
        checks: UploadChecks,
        pending: usize,
    ) -> Self {
        let resumed_bytes = task.bitmap.completed_bytes();
        Self {
            task_id: task.id,
            namespace: req.namespace.clone(),
            source_path: req.source_path.clone(),
            source_file,
            plan,
            bytes_done: AtomicU64::new(resumed_bytes),
            chunks_done: AtomicU64::new((plan.total_parts as u64).saturating_sub(pending as u64)),
            active_workers: AtomicU64::new(0),
            started_at: Instant::now(),
            resumed_bytes,
            task_state: Mutex::new(task.state),
            checks,
        }
    }
}

impl TransferKernel {
    async fn open_upload_source(
        req: &KernelUploadRequest,
    ) -> Result<OpenedUploadSource, EngineError> {
        let src_path = req.source_path.clone();
        let (source_file, meta) = tokio::task::spawn_blocking(move || {
            let file = Arc::new(open_regular_file(&src_path, "upload source")?);
            let meta = file
                .metadata()
                .map_err(|e| EngineError::from_io_with_path(src_path.display().to_string(), e))?;
            Ok::<_, EngineError>((file, meta))
        })
        .await
        .map_err(|e| EngineError::Io(format!("open upload file task failed: {e}")))??;
        let total_size = meta.len();
        if total_size == 0 {
            return Err(EngineError::InvalidInput(
                "cannot upload empty 0-byte file".to_string(),
            ));
        }
        Ok(OpenedUploadSource {
            source_file,
            source_modified: meta.modified().ok(),
            total_size,
        })
    }

    async fn finalize_upload_task(
        &self,
        task: &mut TransferTask,
        shared: &UploadSharedState,
        source_modified: Option<std::time::SystemTime>,
        home_dc: i32,
        claim_tracker: &ClaimTracker,
    ) -> Result<String, EngineError> {
        let source_file = Arc::clone(&shared.source_file);
        let source_path = shared.source_path.clone();
        let total_size = shared.checks.size;
        let checksum = if shared.plan.is_big {
            String::new()
        } else {
            stream_md5_hex(Arc::clone(&source_file), source_path.clone(), total_size).await?
        };
        let checksum = tokio::task::spawn_blocking(move || {
            let current = source_file.metadata().map_err(|e| {
                EngineError::from_io_with_path(source_path.display().to_string(), e)
            })?;
            if current.len() != total_size || current.modified().ok() != source_modified {
                return Err(EngineError::Integrity(format!(
                    "upload source '{}' changed during upload",
                    source_path.display()
                )));
            }
            Ok(checksum)
        })
        .await
        .map_err(|e| EngineError::Io(format!("inspect upload file task failed: {e}")))??;

        self.clear_rate_limit_and_flush(task).await?;
        self.persist_transition(
            task.id,
            TransferState::Running,
            TransferState::Completed,
            None,
            None,
            None,
        )
        .await?;
        claim_tracker.mark_settled(TransferState::Completed);
        self.pool.bus().emit_progress(
            self.upload_progress(shared, home_dc, TransferState::Completed),
            true,
        );
        Ok(checksum)
    }

    async fn run_upload_workers(
        &self,
        shared: &Arc<UploadSharedState>,
        home_dc: i32,
        mut pending_parts: VecDeque<(i32, u64, usize)>,
        cancel: &CancelToken,
    ) -> Option<EngineError> {
        let mut workers = JoinSet::new();
        let mut first_err = None;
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
                let Some((part_idx, off, len)) = pending_parts.pop_front() else {
                    break;
                };
                let kernel = self.clone();
                let us = Arc::clone(shared);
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
                Some(res) = workers.join_next() => match res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => { first_err = Some(err); break; }
                    Err(join_err) => {
                        first_err = Some(EngineError::Io(format!("upload worker panicked: {join_err}")));
                        break;
                    }
                },
                () = cancel.cancelled() => { first_err = Some(EngineError::Canceled); break; }
            }
        }
        if first_err.is_some() {
            workers.shutdown().await;
            self.flush_interrupted_progress(shared.task_id).await;
            // A worker can commit a part and then be stopped while waiting
            // for a rate-limit transition to release the progress lock.
            self.publish_upload_checkpoint(shared, home_dc).await;
        }
        first_err
    }

    /// Executes a streaming chunked upload (`upload.saveFilePart` / `saveBigFilePart`)
    /// without buffering the entire file in memory, persisting chunk progress in `StorageHandle`.
    pub(crate) async fn execute_upload(
        &self,
        req: KernelUploadRequest,
        checks: Option<UploadChecks>,
        ctrl: Arc<TaskControl>,
        claim_tracker: Arc<ClaimTracker>,
    ) -> Result<UploadedFileHandle, EngineError> {
        let cancel = &ctrl.cancel;
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let OpenedUploadSource {
            source_file,
            source_modified,
            total_size,
        } = Self::open_upload_source(&req).await?;
        let checks = self
            .source_checks(&req, &source_file, total_size, checks, cancel)
            .await?;
        let initial_id = req.task_id.unwrap_or_default();
        let (_slot, mut task, plan) = self
            .acquire_slot_and_claim(
                ClaimRequest {
                    initial_id,
                    kind: TransferKind::Upload,
                    namespace: &req.namespace,
                    restart: req.restart,
                    known_total: Some(total_size),
                    destination: Some(req.source_path.clone()),
                    pause_on_cancel: req.pause_on_cancel,
                },
                &ctrl,
                &claim_tracker,
                || self.prepare_upload_claim(&req, initial_id, &checks, source_modified),
            )
            .await?;
        let pending_parts = plan.pending_parts(&task.bitmap, total_size);
        let upload_shared = Arc::new(UploadSharedState::new(
            &task,
            &req,
            source_file,
            plan,
            checks,
            pending_parts.len(),
        ));

        let home_dc = self.pool.backend().home_dc();
        if upload_shared.resumed_bytes > 0 {
            self.publish_upload_checkpoint(&upload_shared, home_dc)
                .await;
        }
        let first_err = self
            .run_upload_workers(&upload_shared, home_dc, pending_parts, cancel)
            .await;
        task.state = *upload_shared.task_state.lock().await;
        if let Some(err) = first_err {
            if err.is_canceled() {
                return self
                    .handle_transfer_cancel(
                        &mut task,
                        ctrl.effective_pause_on_cancel(req.pause_on_cancel),
                        &claim_tracker,
                    )
                    .await;
            }
            return Err(self
                .fail_task_and_emit(&mut task, err, &claim_tracker)
                .await);
        }

        let md5_checksum = match self
            .finalize_upload_task(
                &mut task,
                &upload_shared,
                source_modified,
                home_dc,
                &claim_tracker,
            )
            .await
        {
            Ok(checksum) => checksum,
            Err(err) => {
                return Err(self
                    .fail_task_and_emit(&mut task, err, &claim_tracker)
                    .await);
            }
        };

        Ok(plan.into_handle(req, task.id, md5_checksum, total_size))
    }

    async fn source_checks(
        &self,
        req: &KernelUploadRequest,
        source_file: &Arc<std::fs::File>,
        total_size: u64,
        checks: Option<UploadChecks>,
        cancel: &CancelToken,
    ) -> Result<UploadChecks, EngineError> {
        let part_size = select_upload_part_size(self.config.app.part_size, total_size);
        match checks {
            Some(c) if c.size == total_size && c.part_size == part_size => Ok(c),
            Some(_) => Err(EngineError::Integrity(
                "upload input changed after inspection".into(),
            )),
            None => {
                UploadChecks::inspect(
                    source_file,
                    &req.source_path,
                    total_size,
                    part_size,
                    self.config.app.threads,
                    cancel,
                )
                .await
            }
        }
    }

    async fn send_upload_part(
        &self,
        shared: &UploadSharedState,
        dc_id: i32,
        part_index: i32,
        payload: Vec<u8>,
        cancel: &CancelToken,
    ) -> Result<Result<Duration, ProtocolError>, EngineError> {
        let lease = match self
            .pool
            .acquire_media_lane_proto(dc_id, Some(shared.task_id), cancel)
            .await?
        {
            Ok(lease) => lease,
            Err(proto_err) => return Ok(Err(proto_err)),
        };
        let started = Instant::now();
        let send = async {
            if shared.plan.is_big {
                self.pool
                    .media_pool()
                    .save_big_file_part(
                        &lease,
                        shared.plan.file_id,
                        part_index,
                        shared.plan.total_parts,
                        payload,
                    )
                    .await
            } else {
                self.pool
                    .media_pool()
                    .save_file_part(&lease, shared.plan.file_id, part_index, payload)
                    .await
            }
        };
        tokio::select! {
            r = send => Ok(r.map(|()| started.elapsed())),
            () = cancel.cancelled() => Err(EngineError::Canceled),
        }
    }

    async fn record_upload_part_done(
        &self,
        shared: &UploadSharedState,
        dc_id: i32,
        offset: u64,
        len: usize,
        elapsed: Duration,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        self.pool.adaptive().on_chunk_success(dc_id, elapsed);
        self.storage
            .mark_chunk_done(
                shared.task_id,
                shared.checks.size,
                offset,
                len as u64,
                None,
                tdl_core::now_unix_ms(),
            )
            .await?;
        shared.bytes_done.fetch_add(len as u64, Ordering::Relaxed);
        shared.chunks_done.fetch_add(1, Ordering::Relaxed);
        let state = shared.task_state.lock().await;
        self.pool
            .bus()
            .emit_worker_progress(self.upload_progress(shared, dc_id, *state), cancel);
        Ok(())
    }

    async fn publish_upload_checkpoint(&self, shared: &UploadSharedState, dc_id: i32) {
        let state = shared.task_state.lock().await;
        self.pool
            .bus()
            .emit_progress(self.upload_progress(shared, dc_id, *state), true);
    }

    fn upload_progress(
        &self,
        shared: &UploadSharedState,
        dc_id: i32,
        state: TransferState,
    ) -> TaskProgressSnapshot {
        let (bytes_done, chunks_done, active_workers) = if state == TransferState::Completed {
            (shared.checks.size, shared.plan.total_parts as u64, 0)
        } else {
            (
                shared.bytes_done.load(Ordering::Acquire),
                shared.chunks_done.load(Ordering::Acquire),
                shared.active_workers.load(Ordering::Acquire) as usize,
            )
        };
        let (bytes_per_sec, eta_seconds) = super::rate_and_eta(
            bytes_done,
            shared.resumed_bytes,
            shared.checks.size,
            shared.started_at.elapsed().as_secs_f64(),
        );
        TaskProgressSnapshot {
            task_id: shared.task_id,
            namespace: shared.namespace.clone(),
            kind: TransferKind::Upload,
            state,
            bytes_done,
            total_bytes: shared.checks.size,
            chunks_done,
            total_chunks: shared.plan.total_parts as u64,
            bytes_per_sec,
            eta_seconds,
            active_workers,
            target_workers: self
                .pool
                .adaptive()
                .target_workers(dc_id, self.config.app.threads),
            updated_at_ms: tdl_core::now_unix_ms(),
        }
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

        let mut retries = 0u32;
        let mut flood_retries = 0u32;
        let max_retries = self.config.max_chunk_retries;
        let max_flood_retries = self.config.max_flood_retries();
        loop {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let payload = read_part_at_file(
                Arc::clone(&shared.source_file),
                shared.source_path.clone(),
                offset,
                len,
            )
            .await?;
            if shared.checks.hashes.get(part_index as usize)
                != Some(&<[u8; 32]>::from(Sha256::digest(&payload)))
            {
                return Err(EngineError::Integrity(format!(
                    "upload source '{}' changed after inspection",
                    shared.source_path.display()
                )));
            }
            match self
                .send_upload_part(&shared, dc_id, part_index, payload, &cancel)
                .await?
            {
                Ok(elapsed) => {
                    return self
                        .record_upload_part_done(&shared, dc_id, offset, len, elapsed, &cancel)
                        .await;
                }
                Err(ProtocolError::TransientDisconnect(msg)) => {
                    backoff_transient_disconnect(
                        &self.pool,
                        dc_id,
                        true,
                        &mut retries,
                        max_retries,
                        || {
                            format!(
                                "upload part {part_index} failed after {max_retries} retries: {msg}"
                            )
                        },
                        &cancel,
                    )
                    .await?;
                }
                Err(err) => {
                    FloodHandler::Shared {
                        kernel: self,
                        task_id: shared.task_id,
                        state: &shared.task_state,
                    }
                    .retry_flood(
                        &self.pool,
                        &mut flood_retries,
                        max_flood_retries,
                        dc_id,
                        err,
                        &cancel,
                    )
                    .await?;
                }
            }
        }
    }
}
