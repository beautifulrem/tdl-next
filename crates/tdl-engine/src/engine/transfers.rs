use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tdl_core::{TransferId, TransferKind, TransferState, TransferTask};

use super::{EngineHandle, EngineInner, TaskControl};
use crate::cancel::CancelToken;
use crate::error::EngineError;
use crate::events::EngineEvent;
use crate::scheduler::{
    KernelDownloadRequest, KernelDownloadResult, KernelUploadRequest, UploadedFileHandle,
    now_unix_ms,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum DestCollisionKey {
    #[cfg(any(target_os = "macos", windows))]
    Folded(String),
    #[cfg(not(any(target_os = "macos", windows)))]
    Exact(std::path::PathBuf),
}

pub(crate) fn dest_collision_key(path: &Path) -> DestCollisionKey {
    #[cfg(any(target_os = "macos", windows))]
    {
        DestCollisionKey::Folded(path.to_string_lossy().to_lowercase())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        DestCollisionKey::Exact(path.to_path_buf())
    }
}

struct ActiveDestGuard {
    inner: Arc<EngineInner>,
    key: DestCollisionKey,
}

impl Drop for ActiveDestGuard {
    fn drop(&mut self) {
        self.inner
            .active_destinations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

impl EngineHandle {
    fn acquire_active_dest_guard(&self, dest: &Path) -> Result<ActiveDestGuard, EngineError> {
        let key = dest_collision_key(dest);
        let inserted = self
            .inner
            .active_destinations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone());
        if !inserted {
            return Err(EngineError::InvalidInput(format!(
                "destination '{}' already has an active download in progress",
                dest.display()
            )));
        }
        Ok(ActiveDestGuard {
            inner: Arc::clone(&self.inner),
            key,
        })
    }

    /// Executes a kernel download with cooperative cancellation and persistent `.part` / bitmap tracking.
    pub async fn run_download(
        &self,
        mut req: KernelDownloadRequest,
        cancel: CancelToken,
    ) -> Result<KernelDownloadResult, EngineError> {
        let task_id = req.task_id.unwrap_or_default();
        req.task_id = Some(task_id);

        let resolved_paths = crate::disk::resolve_download_paths(
            &req.base_dir,
            &req.relative_path,
            task_id,
            req.create_base_dir,
        )?;
        let _dest_guard = self.acquire_active_dest_guard(resolved_paths.final_path.as_path())?;
        self.run_tracked_task(task_id, cancel, |task_cancel| {
            self.inner.kernel.execute_download(req, task_cancel)
        })
        .await
    }

    /// Executes a kernel chunked upload with streaming bounded disk reads and persistent progress.
    pub async fn run_upload(
        &self,
        mut req: KernelUploadRequest,
        cancel: CancelToken,
    ) -> Result<UploadedFileHandle, EngineError> {
        let task_id = req.task_id.unwrap_or_default();
        req.task_id = Some(task_id);
        self.run_tracked_task(task_id, cancel, |task_cancel| {
            self.inner.kernel.execute_upload(req, task_cancel)
        })
        .await
    }

    async fn run_tracked_task<F, Fut, T>(
        &self,
        task_id: TransferId,
        cancel: CancelToken,
        op: F,
    ) -> Result<T, EngineError>
    where
        F: FnOnce(CancelToken) -> Fut,
        Fut: std::future::Future<Output = Result<T, EngineError>>,
    {
        let task_cancel = self.inner.root_cancel.child_token();
        let ctrl = Arc::new(TaskControl {
            cancel: task_cancel.clone(),
            force_cancel_terminal: AtomicBool::new(false),
        });
        self.inner
            .active_tasks
            .write()
            .await
            .insert(task_id, Arc::clone(&ctrl));

        let forward_cancel = tokio::spawn({
            let caller = cancel.clone();
            let tc = task_cancel.clone();
            async move {
                caller.cancelled().await;
                tc.cancel();
            }
        });

        let res = op(task_cancel).await;
        forward_cancel.abort();
        self.inner.active_tasks.write().await.remove(&task_id);

        if matches!(res, Err(EngineError::Canceled)) {
            self.finalize_forced_cancel(task_id, &ctrl).await;
        }
        res
    }

    async fn finalize_forced_cancel(&self, task_id: TransferId, ctrl: &TaskControl) {
        if ctrl.force_cancel_terminal.load(Ordering::Acquire)
            && let Ok(Some(t)) = self.inner.storage.get_task(task_id).await
            && !t.state.is_terminal()
        {
            self.discard_staging(&t).await;
            let now_ms = now_unix_ms();
            let _ = self
                .inner
                .storage
                .update_task_state(
                    task_id,
                    TransferState::Canceled,
                    Some("canceled".into()),
                    None,
                    now_ms,
                )
                .await;
            self.inner.bus.emit(EngineEvent::TaskStateChanged {
                task_id,
                from: Some(t.state),
                to: TransferState::Canceled,
                reason: Some("canceled".into()),
                at_ms: now_ms,
            });
        }
    }
}

impl EngineHandle {
    /// Deletes a canceled download's `.part`: a terminal task can never resume it, and startup
    /// reconciliation skips terminal tasks, so the (possibly preallocated) file would stay forever.
    /// Kept when another unfinished task (e.g. a re-download of the same file) stages into it.
    pub(super) async fn discard_staging(&self, task: &TransferTask) {
        if task.kind != TransferKind::Download {
            return;
        }
        let Some(part) = task.staging_path.as_deref() else {
            return;
        };
        let shared = self
            .inner
            .storage
            .list_tasks(None, None)
            .await
            .map_or(true, |tasks| {
                tasks.iter().any(|t| {
                    t.id != task.id
                        && !t.state.is_terminal()
                        && t.staging_path.as_deref() == Some(part)
                })
            });
        if !shared && std::fs::symlink_metadata(part).is_ok_and(|m| m.is_file()) {
            let _ = std::fs::remove_file(part);
        }
    }
}
