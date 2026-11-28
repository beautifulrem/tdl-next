mod download_known;
mod download_stream;
mod resume;
mod upload;

pub use resume::plan_gap_chunks;
pub(crate) use resume::{now_unix_ms, select_matching_media};

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use tdl_core::{
    ChunkBitmap, MediaDescriptor, Namespace, TransferId, TransferKind, TransferState, TransferTask,
};
use tdl_protocol::UploadedFileDescriptor;
use tdl_storage::{StorageHandle, TransferHistoryEntry};

use crate::cancel::CancelToken;
use crate::config::EngineConfig;
use crate::disk::{StagingPaths, resolve_download_paths};
use crate::error::EngineError;
use crate::events::EngineEvent;
use crate::pool::DcPoolCoordinator;
use crate::takeout::TakeoutLease;
use crate::transfer_lock::{acquire_shared_transfer_lock, transfer_lock_path};
use resume::validate_existing_part_for_resume;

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

pub(super) struct ActiveWorkerGuard<'a>(pub(super) &'a AtomicU64);

impl Drop for ActiveWorkerGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Stateless transfer execution kernel coordinating chunk planning, DC lanes,
/// adaptive concurrency, error recovery, disk I/O, and SQLite persistence.
#[derive(Debug, Clone)]
pub struct TransferKernel {
    pub(super) config: EngineConfig,
    pub(super) storage: StorageHandle,
    pub(super) pool: Arc<DcPoolCoordinator>,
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
        let _transfer_lock =
            acquire_shared_transfer_lock(transfer_lock_path(&self.storage, &self.config)).await?;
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

    pub(super) async fn transition_to_running(
        &self,
        task: &mut TransferTask,
    ) -> Result<(), EngineError> {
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

    pub(super) async fn handle_download_cancel(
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

    pub(super) async fn handle_upload_cancel<T>(
        &self,
        task: &mut TransferTask,
    ) -> Result<T, EngineError> {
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

    pub(super) async fn mark_task_failed(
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
}
