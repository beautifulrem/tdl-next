use std::collections::hash_map::Entry;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tdl_core::{TransferId, TransferKind, TransferState, TransferTask};

use super::{EngineHandle, EngineInner, TaskControl};
use crate::CancelToken;
use crate::disk::StagingPaths;
use crate::error::EngineError;
use crate::scheduler::{
    KernelDownloadRequest, KernelDownloadResult, KernelUploadRequest, UploadedFileHandle,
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

struct ActiveDownloadPathsGuard {
    inner: Arc<EngineInner>,
    keys: [DestCollisionKey; 2],
}

impl Drop for ActiveDownloadPathsGuard {
    fn drop(&mut self) {
        let mut active = self
            .inner
            .active_download_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for key in &self.keys {
            active.remove(key);
        }
    }
}

/// Keeps a running transfer's [`TaskControl`] registered until the transfer ends or its future is
/// dropped, so pause/cancel never reach a control nothing listens to.
struct ActiveTaskGuard<'a> {
    inner: &'a EngineInner,
    task_id: TransferId,
}

impl<'a> ActiveTaskGuard<'a> {
    fn register(
        inner: &'a EngineInner,
        task_id: TransferId,
        ctrl: Arc<TaskControl>,
    ) -> Result<Self, EngineError> {
        let mut tasks = inner.active_tasks.lock().unwrap_or_else(|e| e.into_inner());
        let Entry::Vacant(entry) = tasks.entry(task_id) else {
            return Err(EngineError::InvalidInput(format!(
                "task {task_id} already has an active transfer in progress"
            )));
        };
        entry.insert(ctrl);
        Ok(Self { inner, task_id })
    }
}

impl Drop for ActiveTaskGuard<'_> {
    fn drop(&mut self) {
        self.inner
            .active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.task_id);
    }
}

impl EngineHandle {
    fn acquire_active_download_paths(
        &self,
        paths: &StagingPaths,
    ) -> Result<ActiveDownloadPathsGuard, EngineError> {
        let final_path = paths.final_path.as_path();
        let part_path = paths.part_path.as_path();
        let keys = [
            dest_collision_key(final_path),
            dest_collision_key(part_path),
        ];
        let mut active = self
            .inner
            .active_download_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (path, key) in [final_path, part_path].into_iter().zip(&keys) {
            if active.contains(key) {
                return Err(EngineError::InvalidInput(format!(
                    "download path '{}' is already in use by an active download",
                    path.display()
                )));
            }
        }
        active.extend(keys.iter().cloned());
        Ok(ActiveDownloadPathsGuard {
            inner: Arc::clone(&self.inner),
            keys,
        })
    }

    /// Executes a kernel download with cooperative cancellation and persistent `.part` / bitmap tracking.
    pub async fn run_download(
        &self,
        req: KernelDownloadRequest,
        cancel: CancelToken,
    ) -> Result<KernelDownloadResult, EngineError> {
        let task_id = req.task_id.unwrap_or_default();

        let resolved_paths = crate::disk::resolve_download_paths(
            &req.base_dir,
            &req.relative_path,
            task_id,
            req.create_base_dir,
        )?;
        let _paths_guard = self.acquire_active_download_paths(&resolved_paths)?;
        self.run_tracked_task(task_id, cancel, |task_cancel| {
            self.inner
                .kernel
                .execute_download(req, task_id, resolved_paths, task_cancel)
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
        let registration = ActiveTaskGuard::register(&self.inner, task_id, Arc::clone(&ctrl))?;

        let mut op = std::pin::pin!(op(task_cancel.clone()));
        let res = tokio::select! {
            res = op.as_mut() => res,
            () = cancel.cancelled() => {
                // Let the transfer persist its paused or canceled state before returning.
                task_cancel.cancel();
                op.await
            }
        };
        // Unregister BEFORE inspecting `force_cancel_terminal` so any concurrent `cancel_task`
        // either sets the flag before unregistering or observes the task as inactive afterward.
        drop(registration);
        self.finalize_canceled_task(task_id, &ctrl, matches!(res, Err(EngineError::Canceled)))
            .await;
        res
    }

    async fn finalize_canceled_task(
        &self,
        task_id: TransferId,
        ctrl: &TaskControl,
        was_canceled: bool,
    ) {
        let forced = ctrl.force_cancel_terminal.load(Ordering::Acquire);
        if !forced && !was_canceled {
            return;
        }
        let Ok(Some(t)) = self.inner.storage.get_task(task_id).await else {
            return;
        };
        if forced && !t.state.is_terminal() {
            let via: &[TransferState] = if t.state == TransferState::Failed {
                &[TransferState::Queued]
            } else {
                &[]
            };
            if self
                .inner
                .kernel
                .persist_transition(
                    task_id,
                    t.state,
                    via,
                    TransferState::Canceled,
                    Some("canceled".into()),
                    None,
                )
                .await
                .is_ok()
            {
                self.discard_staging(&t, false).await;
            }
        } else if t.state == TransferState::Canceled {
            self.discard_staging(&t, false).await;
        }
    }
}

impl EngineHandle {
    /// Deletes a canceled download's `.part`: a terminal task can never resume it, and startup
    /// reconciliation skips terminal tasks, so the (possibly preallocated) file would stay forever.
    /// Kept when another unfinished task (or an active in-process download when
    /// `check_active_paths` is set) stages into it.
    pub(super) async fn discard_staging(&self, task: &TransferTask, check_active_paths: bool) {
        if task.kind != TransferKind::Download {
            return;
        }
        let Some(part) = task.staging_path.as_deref() else {
            return;
        };
        let part_key = dest_collision_key(part);
        if check_active_paths
            && self
                .inner
                .active_download_paths
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&part_key)
        {
            return;
        }
        let shared = self
            .inner
            .storage
            .list_tasks(None, None)
            .await
            .map_or(true, |tasks| {
                tasks.iter().any(|t| {
                    t.id != task.id
                        && !t.state.is_terminal()
                        && t.staging_path
                            .as_deref()
                            .is_some_and(|p| dest_collision_key(p) == part_key)
                })
            });
        if !shared {
            let part_owned = part.to_path_buf();
            let _ = tokio::task::spawn_blocking(move || {
                if std::fs::symlink_metadata(&part_owned).is_ok_and(|m| m.is_file()) {
                    let _ = std::fs::remove_file(&part_owned);
                }
            })
            .await;
        }
    }
}
