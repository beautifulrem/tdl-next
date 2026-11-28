use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tdl_core::{
    ChunkBitmap, Namespace, TransferId, TransferKind, TransferState, TransferTask,
    validate_upload_part,
};
use tdl_protocol::{
    MAX_UPLOAD_PART_SIZE, MediaLanePurpose, ProtocolError, UploadedFileDescriptor,
    should_use_big_file,
};
use tdl_storage::TransferHistoryEntry;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use super::resume::{now_unix_ms, random_positive_i64};
use super::{ActiveWorkerGuard, KernelUploadRequest, TransferKernel, UploadedFileHandle};
use crate::cancel::CancelToken;
use crate::disk::BoundedDiskReader;
use crate::error::EngineError;
use crate::events::{EngineEvent, TaskProgressSnapshot};
use crate::transfer_lock::{acquire_shared_transfer_lock, transfer_lock_path};

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct UploadResumeState {
    file_id: i64,
    part_size: i32,
    #[serde(default)]
    mtime_secs: Option<i64>,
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

impl TransferKernel {
    /// Executes a streaming chunked upload (`upload.saveFilePart` / `saveBigFilePart`)
    /// without buffering the entire file in memory, persisting chunk progress in `StorageHandle`.
    pub async fn execute_upload(
        &self,
        req: KernelUploadRequest,
        cancel: CancelToken,
    ) -> Result<UploadedFileHandle, EngineError> {
        let _transfer_lock =
            acquire_shared_transfer_lock(transfer_lock_path(&self.storage, &self.config)).await?;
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
}
