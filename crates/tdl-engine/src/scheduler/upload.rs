use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use tdl_core::{
    ChunkBitmap, Namespace, TransferId, TransferKind, TransferState, TransferTask,
    validate_upload_part,
};
use tdl_protocol::{
    MAX_UPLOAD_PART_SIZE, ProtocolError, UploadedFileDescriptor, should_use_big_file,
};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use super::download_common::{FloodStateTarget, ProgressParams, extract_flood_wait};
use super::resume::now_unix_ms;
use super::{
    ActiveWorkerGuard, KernelUploadRequest, TransferKernel, UploadedFileHandle, validate_task_owner,
};
use crate::CancelToken;
use crate::disk::BoundedDiskReader;
use crate::error::EngineError;
use crate::events::EngineEvent;
use crate::transfer_lock::{acquire_shared_transfer_lock, transfer_lock_path};

/// The `app_metadata` key of an upload's [`UploadResumeState`].
pub(super) fn upload_state_key(id: TransferId) -> String {
    format!("upload_state:{id}")
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct UploadResumeState {
    file_id: i64,
    part_size: i32,
    #[serde(default)]
    mtime_secs: Option<i64>,
    #[serde(default)]
    mtime_subsec_nanos: Option<u32>,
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
    /// Bytes sent so far, including `resumed_bytes`; parts never overlap.
    bytes_done: AtomicU64,
    chunks_done: AtomicU64,
    total_chunks: u64,
    active_workers: AtomicU64,
    started_at: Instant,
    /// Bytes already present in the bitmap when this upload started; excluded from the
    /// reported rate so resumed uploads do not inflate it.
    resumed_bytes: u64,
    task_state: Mutex<TransferState>,
    max_chunk_retries: u32,
}

struct PreparedUpload {
    source_file: Arc<std::fs::File>,
    source_modified: Option<std::time::SystemTime>,
    total_size: u64,
    is_big: bool,
    file_id: i64,
    part_size: i32,
    task: TransferTask,
}

impl TransferKernel {
    async fn init_upload_task(
        &self,
        req: &KernelUploadRequest,
    ) -> Result<PreparedUpload, EngineError> {
        let src_path = req.source_path.clone();
        let (source_file, meta) = tokio::task::spawn_blocking(move || {
            let file = BoundedDiskReader::open_checked(&src_path)?;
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
        let source_modified = meta.modified().ok();
        let src_mtime = source_modified.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        let src_mtime_secs = src_mtime.map(|d| d.as_secs() as i64);
        let src_mtime_subsec_nanos = src_mtime.map(|d| d.subsec_nanos());

        let now_ms = now_unix_ms();
        const TELEGRAM_MAX_UPLOAD_PARTS: u64 = 4000;
        let mut part_size = self.config.app.part_size.clamp(1024, MAX_UPLOAD_PART_SIZE);
        if validate_upload_part(part_size, false).is_err() {
            part_size = MAX_UPLOAD_PART_SIZE;
        }
        while total_size.div_ceil(part_size as u64) > TELEGRAM_MAX_UPLOAD_PARTS
            && part_size < MAX_UPLOAD_PART_SIZE
        {
            part_size = (part_size * 2).min(MAX_UPLOAD_PART_SIZE);
        }
        let is_big = should_use_big_file(total_size);

        let initial_id = req.task_id.unwrap_or_default();
        let meta_key = upload_state_key(initial_id);

        let existing = self.storage.get_task(initial_id).await?;
        if let Some(task) = &existing {
            validate_task_owner(task, TransferKind::Upload, &req.namespace)?;
        }
        let existing = existing.filter(|_| !req.restart);
        let saved = if let Some(task) = &existing {
            if task.state.is_terminal() {
                return Err(EngineError::InvalidState(initial_id, task.state));
            }
            self.storage
                .get_app_metadata(&meta_key)
                .await?
                .and_then(|raw| serde_json::from_str::<UploadResumeState>(&raw).ok())
                .filter(|state| {
                    task.destination.as_deref() == Some(req.source_path.as_path())
                        && task.bitmap.total_size() == total_size
                        && state.mtime_secs.is_none_or(|m| Some(m) == src_mtime_secs)
                        && state
                            .mtime_subsec_nanos
                            .is_none_or(|ns| Some(ns) == src_mtime_subsec_nanos)
                        && state.file_id > 0
                        && validate_upload_part(state.part_size, false).is_ok()
                })
        } else {
            None
        };

        let had_task = existing.is_some();
        let mut task = existing.unwrap_or_else(|| {
            let mut task = TransferTask::new(
                req.namespace.clone(),
                TransferKind::Upload,
                total_size,
                now_ms,
            );
            task.id = initial_id;
            task
        });
        let state = if let Some(state) = saved {
            state
        } else {
            let state = UploadResumeState {
                // The v4 version nibble keeps the low 63 bits of the LE value nonzero.
                file_id: TransferId::new().as_uuid().to_u128_le() as i64 & i64::MAX,
                part_size,
                mtime_secs: src_mtime_secs,
                mtime_subsec_nanos: src_mtime_subsec_nanos,
            };
            let json = serde_json::to_string(&state).map_err(|e| EngineError::Io(e.to_string()))?;
            // A crash must not pair either file ID with the other file's recorded parts.
            if had_task || req.restart {
                self.storage.delete_app_metadata(&meta_key).await?;
            }
            task.bitmap = ChunkBitmap::new(total_size);
            task.destination = Some(req.source_path.clone());
            task.updated_at_ms = now_ms;
            self.storage.upsert_task(&task).await?;
            self.storage
                .save_app_metadata(&meta_key, &json, now_ms)
                .await?;
            state
        };

        Ok(PreparedUpload {
            source_file,
            source_modified,
            total_size,
            is_big,
            file_id: state.file_id,
            part_size: state.part_size,
            task,
        })
    }

    async fn finalize_upload_task(
        &self,
        task: &mut TransferTask,
        source_file: Arc<std::fs::File>,
        source_path: PathBuf,
        source_modified: Option<std::time::SystemTime>,
        total_size: u64,
        is_big: bool,
    ) -> Result<String, EngineError> {
        let checksum = if is_big {
            String::new()
        } else {
            BoundedDiskReader::stream_md5_hex(
                Arc::clone(&source_file),
                source_path.clone(),
                total_size,
            )
            .await?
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

        if task.state == TransferState::WaitingRateLimit {
            *task = self
                .persist_transition(
                    task.id,
                    TransferState::WaitingRateLimit,
                    &[],
                    TransferState::Running,
                    None,
                    None,
                )
                .await?;
        }
        self.storage.flush().await?;
        self.persist_transition(
            task.id,
            TransferState::Running,
            &[],
            TransferState::Completed,
            None,
            None,
        )
        .await?;
        Ok(checksum)
    }

    async fn fail_upload_task(&self, task: &mut TransferTask, err: &EngineError) {
        let _ = self.mark_task_failed(task, &err.to_string()).await;
        self.pool.bus().emit(EngineEvent::Error {
            task_id: Some(task.id),
            message: err.to_string(),
            retryable: err.is_retryable(),
        });
    }

    /// Executes a streaming chunked upload (`upload.saveFilePart` / `saveBigFilePart`)
    /// without buffering the entire file in memory, persisting chunk progress in `StorageHandle`.
    pub async fn execute_upload(
        &self,
        req: KernelUploadRequest,
        cancel: CancelToken,
    ) -> Result<UploadedFileHandle, EngineError> {
        let _transfer_lock =
            acquire_shared_transfer_lock(transfer_lock_path(&self.storage, &self.config)).await?;
        let PreparedUpload {
            source_file,
            source_modified,
            total_size,
            is_big,
            file_id,
            part_size: effective_part_size,
            mut task,
        } = self.init_upload_task(&req).await?;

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
                return self
                    .handle_transfer_cancel(&mut task, req.pause_on_cancel)
                    .await;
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

        let completed_chunks = total_parts_u64.saturating_sub(pending_parts.len() as u64);
        let upload_shared = Arc::new(UploadSharedState {
            task_id,
            namespace: req.namespace.clone(),
            source_path: req.source_path.clone(),
            source_file: Arc::clone(&source_file),
            file_id,
            total_parts,
            is_big,
            total_size,
            bytes_done: AtomicU64::new(task.bitmap.completed_bytes()),
            chunks_done: AtomicU64::new(completed_chunks),
            total_chunks: total_parts_u64,
            active_workers: AtomicU64::new(0),
            started_at: Instant::now(),
            resumed_bytes: task.bitmap.completed_bytes(),
            task_state: Mutex::new(task.state),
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
                let Some((part_idx, off, len)) = pending_parts.pop_front() else {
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
            workers.shutdown().await;
            let _ = self.storage.flush().await;
            task.state = *upload_shared.task_state.lock().await;
            if err.is_canceled() {
                return self
                    .handle_transfer_cancel(&mut task, req.pause_on_cancel)
                    .await;
            }
            self.fail_upload_task(&mut task, &err).await;
            return Err(err);
        }

        task.state = *upload_shared.task_state.lock().await;
        let md5_checksum = match self
            .finalize_upload_task(
                &mut task,
                source_file,
                req.source_path,
                source_modified,
                total_size,
                is_big,
            )
            .await
        {
            Ok(checksum) => checksum,
            Err(err) => {
                self.fail_upload_task(&mut task, &err).await;
                return Err(err);
            }
        };

        self.emit_progress(ProgressParams {
            task_id,
            namespace: &req.namespace,
            kind: TransferKind::Upload,
            state: TransferState::Completed,
            bytes_done: total_size,
            resumed_bytes: upload_shared.resumed_bytes,
            total_bytes: total_size,
            chunks_done: total_parts_u64,
            total_chunks: total_parts_u64.max(1),
            started_at: upload_shared.started_at,
            eta_override: Some(0),
            active_workers: 0,
            target_workers: self
                .pool
                .adaptive()
                .target_workers(home_dc, self.config.app.threads),
            force: true,
        });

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

    async fn send_upload_part(
        &self,
        shared: &UploadSharedState,
        dc_id: i32,
        part_index: i32,
        payload: Vec<u8>,
        cancel: &CancelToken,
    ) -> Result<Result<(), ProtocolError>, EngineError> {
        let lease = match self
            .pool
            .acquire_media_lane_proto(dc_id, Some(shared.task_id), cancel)
            .await?
        {
            Ok(lease) => lease,
            Err(proto_err) => return Ok(Err(proto_err)),
        };
        if shared.is_big {
            tokio::select! {
                r = self.pool.media_pool().save_big_file_part(
                    &lease,
                    shared.file_id,
                    part_index,
                    shared.total_parts,
                    payload,
                ) => Ok(r),
                () = cancel.cancelled() => Err(EngineError::Canceled),
            }
        } else {
            tokio::select! {
                r = self.pool.media_pool().save_file_part(
                    &lease,
                    shared.file_id,
                    part_index,
                    payload,
                ) => Ok(r),
                () = cancel.cancelled() => Err(EngineError::Canceled),
            }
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
        let max_flood_retries = shared.max_chunk_retries.max(3);

        loop {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let payload = BoundedDiskReader::read_part_at_file(
                Arc::clone(&shared.source_file),
                shared.source_path.clone(),
                offset,
                len,
            )
            .await?;
            let started = Instant::now();
            let res = self
                .send_upload_part(&shared, dc_id, part_index, payload, &cancel)
                .await?;

            match res {
                Ok(()) => {
                    self.pool
                        .adaptive()
                        .on_chunk_success(dc_id, started.elapsed());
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
                    let bytes_done =
                        shared.bytes_done.fetch_add(len as u64, Ordering::Relaxed) + len as u64;
                    let done_chunks = shared.chunks_done.fetch_add(1, Ordering::Relaxed) + 1;
                    self.emit_progress(ProgressParams {
                        task_id: shared.task_id,
                        namespace: &shared.namespace,
                        kind: TransferKind::Upload,
                        state: TransferState::Running,
                        bytes_done,
                        resumed_bytes: shared.resumed_bytes,
                        total_bytes: shared.total_size,
                        chunks_done: done_chunks,
                        total_chunks: shared.total_chunks,
                        started_at: shared.started_at,
                        eta_override: None,
                        active_workers: shared.active_workers.load(Ordering::Acquire) as usize,
                        target_workers: self
                            .pool
                            .adaptive()
                            .target_workers(dc_id, self.config.app.threads),
                        force: false,
                    });
                    return Ok(());
                }
                Err(ProtocolError::TransientDisconnect(msg)) => {
                    self.handle_transient_disconnect(
                        dc_id,
                        &mut retries,
                        shared.max_chunk_retries,
                        || {
                            format!(
                                "upload part {part_index} failed after {} retries: {msg}",
                                shared.max_chunk_retries
                            )
                        },
                        &cancel,
                    )
                    .await?;
                }
                Err(err) => {
                    if let Some((flood_dc, seconds, premium)) = extract_flood_wait(&err, dc_id) {
                        self.record_and_check_flood_retry(
                            &mut flood_retries,
                            max_flood_retries,
                            flood_dc,
                            seconds,
                            premium,
                        )?;
                        let mut target = FloodStateTarget::Shared(&shared.task_state);
                        self.handle_download_flood_wait(
                            shared.task_id,
                            &mut target,
                            flood_dc,
                            seconds,
                            premium,
                            &cancel,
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
