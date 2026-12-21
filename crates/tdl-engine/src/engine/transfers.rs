use std::collections::hash_map::Entry;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use tdl_core::{TransferId, TransferState};
use tdl_storage::TaskStateUpdateOutcome;

use super::{
    ActiveTaskEntry, CTRL_CANCEL, CTRL_NONE, CTRL_PAUSE, ClaimPhase, ClaimTracker, EngineHandle,
    EngineInner, TaskControl, TaskTransitionGuard,
};
use crate::CancelToken;
use crate::disk::{DestCollisionKey, StagingPaths, dest_collision_key};
use crate::error::EngineError;
use crate::scheduler::{
    KernelDownloadRequest, KernelDownloadResult, KernelUploadRequest, UploadedFileHandle,
};
use crate::services::dl::DownloadTarget;
use crate::transfer_lock::TransferLocks;

pub(crate) struct ActiveDownloadPathsGuard {
    inner: Arc<EngineInner>,
    keys: Vec<DestCollisionKey>,
}

impl Drop for ActiveDownloadPathsGuard {
    fn drop(&mut self) {
        let mut active = self
            .inner
            .transfers
            .active_download_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for key in &self.keys {
            active.remove(key);
        }
    }
}

/// Keeps a running transfer's [`TaskControl`] (and any reserved download paths) registered until
/// the transfer ends or its future is dropped, so pause/cancel never reach a control nothing
/// listens to and release stays atomic with `active_download_paths`.
struct ActiveTaskGuard<'a> {
    inner: &'a Arc<EngineInner>,
    task_id: TransferId,
    paths_guard: Option<ActiveDownloadPathsGuard>,
    claim: Arc<ClaimTracker>,
    transfer_lock: Option<TransferLocks>,
    pause_on_drop: bool,
    armed: bool,
}

impl<'a> ActiveTaskGuard<'a> {
    async fn register(
        inner: &'a Arc<EngineInner>,
        task_id: TransferId,
        ctrl: Arc<TaskControl>,
        paths: Option<&StagingPaths>,
        cancel: &CancelToken,
    ) -> Result<Self, EngineError> {
        loop {
            let mut wait_rx = {
                let mut tasks = inner
                    .transfers
                    .active_tasks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if cancel.is_cancelled() || inner.root_cancel.is_cancelled() {
                    return Err(EngineError::Canceled);
                }
                match tasks.entry(task_id) {
                    Entry::Vacant(entry) => {
                        let paths_guard = paths
                            .map(|p| acquire_active_download_paths(inner, p))
                            .transpose()?;
                        entry.insert(ActiveTaskEntry::Running(ctrl));
                        return Ok(Self {
                            inner,
                            task_id,
                            paths_guard,
                            claim: Arc::default(),
                            transfer_lock: None,
                            pause_on_drop: true,
                            armed: true,
                        });
                    }
                    Entry::Occupied(entry) => match entry.get() {
                        ActiveTaskEntry::Running(_) => {
                            return Err(EngineError::InvalidInput(format!(
                                "task {task_id} already has an active transfer in progress"
                            )));
                        }
                        ActiveTaskEntry::Transitioning(rx) => rx.clone(),
                    },
                }
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(EngineError::Canceled),
                () = inner.root_cancel.cancelled() => return Err(EngineError::Canceled),
                _ = wait_rx.changed() => {}
            }
        }
    }

    fn held_keys(&self) -> &[DestCollisionKey] {
        self.paths_guard.as_ref().map_or(&[], |g| g.keys.as_slice())
    }

    /// Atomically unregisters an unclaimed `task_id` and releases `paths_guard`.
    /// If a concurrent `pause_task` or `cancel_task` recorded an explicit control request before
    /// we acquired `active_tasks`, hands off to a [`TaskTransitionGuard`] so the caller can apply
    /// that transition to a genuinely idle task without leaving a race window or touching
    /// persisted active rows.
    fn release_unclaimed(
        mut self,
        ctrl: &TaskControl,
    ) -> Option<(TransferState, &'static str, TaskTransitionGuard)> {
        let mut tasks = self
            .inner
            .transfers
            .active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.armed = false;
        drop(self.paths_guard.take());
        let target = match ctrl.requested_control.load(Ordering::Acquire) {
            CTRL_CANCEL => Some((TransferState::Canceled, "canceled")),
            CTRL_PAUSE => Some((TransferState::Paused, "paused")),
            _ => None,
        };
        if let Some((to, reason)) = target {
            let (done_tx, done_rx) = tokio::sync::watch::channel(());
            tasks.insert(self.task_id, ActiveTaskEntry::Transitioning(done_rx));
            Some((
                to,
                reason,
                TaskTransitionGuard {
                    inner: Arc::clone(self.inner),
                    task_id: self.task_id,
                    done: Some(done_tx),
                    _locks: self.transfer_lock.take(),
                },
            ))
        } else {
            tasks.remove(&self.task_id);
            None
        }
    }

    /// Atomically unregisters `task_id` and releases `paths_guard` unless a concurrent
    /// `cancel_task` requested `CTRL_CANCEL` before we acquired `active_tasks`.
    fn try_release(&mut self, ctrl: &TaskControl, finalized_forced: bool) -> bool {
        let mut tasks = self
            .inner
            .transfers
            .active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !finalized_forced && ctrl.requested_control.load(Ordering::Acquire) == CTRL_CANCEL {
            return false;
        }
        tasks.remove(&self.task_id);
        drop(self.paths_guard.take());
        self.armed = false;
        true
    }
}

impl Drop for ActiveTaskGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut tasks = self
            .inner
            .transfers
            .active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = tasks.remove(&self.task_id);
        let pending = self.claim.take_pending();
        if (self.claim.phase() == ClaimPhase::Active || pending.is_some())
            && let Some(ActiveTaskEntry::Running(ctrl)) = entry
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            // Keep controls and reconciliation out until the writer has settled
            // any in-flight claim and our interrupted attempt has been retired.
            ctrl.cancel.cancel();
            let (tx, rx) = tokio::sync::watch::channel(());
            let task_id = self.task_id;
            tasks.insert(task_id, ActiveTaskEntry::Transitioning(rx));
            drop(tasks);
            let guard = TaskTransitionGuard {
                inner: Arc::clone(self.inner),
                task_id,
                done: Some(tx),
                _locks: None,
            };
            let engine = EngineHandle {
                inner: Arc::clone(self.inner),
            };
            let pause_on_drop = self.pause_on_drop;
            let paths = self.paths_guard.take();
            let transfer_lock = self.transfer_lock.take();
            runtime.spawn(async move {
                if let Some(receipt) = pending
                    && receipt.await.is_err()
                {
                    // We did not claim this row. An active row can belong to another process.
                    drop(paths);
                    drop(transfer_lock);
                    drop(guard);
                    return;
                }
                let forced = ctrl.requested_control.load(Ordering::Acquire) == CTRL_CANCEL;
                let keys = paths.as_ref().map_or(&[][..], |g| g.keys.as_slice());
                if let Err(err) = engine
                    .finalize_canceled_task(
                        task_id,
                        ClaimPhase::Active,
                        forced,
                        true,
                        ctrl.effective_pause_on_cancel(pause_on_drop),
                        keys,
                    )
                    .await
                {
                    engine.bus().emit(crate::EngineEvent::Error {
                        task_id: Some(task_id),
                        message: err.to_string(),
                        retryable: err.is_retryable(),
                    });
                }
                drop(paths);
                drop(transfer_lock);
                drop(guard);
            });
        } else {
            drop(self.paths_guard.take());
        }
    }
}

fn acquire_active_download_paths(
    inner: &Arc<EngineInner>,
    paths: &StagingPaths,
) -> Result<ActiveDownloadPathsGuard, EngineError> {
    let final_path = paths.final_path.as_path();
    let part_path = paths.part_path.as_path();
    let keys = vec![
        dest_collision_key(final_path),
        dest_collision_key(part_path),
    ];
    let mut active = inner
        .transfers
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
        inner: Arc::clone(inner),
        keys,
    })
}

impl EngineHandle {
    pub(super) fn try_reserve_staging_path(
        &self,
        key: DestCollisionKey,
    ) -> Option<ActiveDownloadPathsGuard> {
        let mut active = self
            .inner
            .transfers
            .active_download_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !active.insert(key.clone()) {
            return None;
        }
        Some(ActiveDownloadPathsGuard {
            inner: Arc::clone(&self.inner),
            keys: vec![key],
        })
    }

    /// Reserves a single destination path in `active_download_paths` (used by `--rewrite-ext`
    /// to prevent racing or clobbering a concurrent active download targeting the rewritten name).
    pub(crate) fn try_reserve_download_path(
        &self,
        path: &Path,
    ) -> Result<ActiveDownloadPathsGuard, EngineError> {
        self.try_reserve_staging_path(dest_collision_key(path))
            .ok_or_else(|| {
                EngineError::InvalidInput(format!(
                    "destination '{}' is currently reserved by another active download",
                    path.display()
                ))
            })
    }

    /// Executes a kernel download with cooperative cancellation and persistent `.part` / bitmap tracking.
    pub async fn run_download(
        &self,
        req: KernelDownloadRequest,
        cancel: CancelToken,
    ) -> Result<KernelDownloadResult, EngineError> {
        self.run_download_to(req, DownloadTarget::File(None), None, cancel)
            .await
    }

    /// Re-dispatches a persisted download with its original extension policy. Never opts into overwriting existing files.
    pub async fn resume_download(
        &self,
        mut req: KernelDownloadRequest,
        cancel: CancelToken,
    ) -> Result<KernelDownloadResult, EngineError> {
        self.validate_transfer_namespace(&req.namespace)?;
        // Clone forwards stage into data_dir/staging/clone_* temp dirs (also true for tasks
        // written by older versions); such rows must never be resurrected as downloads.
        let staging_root = self.config().app.data_dir.join("staging");
        if req
            .base_dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("clone_"))
            && let Some(parent) = req.base_dir.parent()
            && (parent == staging_root
                || std::fs::canonicalize(&staging_root).is_ok_and(|p| p == parent))
        {
            return Err(EngineError::InvalidInput(
                "temporary clone downloads cannot be resumed; re-run tdln fwd".into(),
            ));
        }
        let id = req
            .task_id
            .ok_or_else(|| EngineError::InvalidInput("missing resume task id".into()))?;
        let rewrite = self.inner.kernel.resume_rewrite(id).await?;
        if let Some(file) = self.retry_publication(id, &req, &cancel).await? {
            return Ok(file);
        }
        req.restart = false;
        req.overwrite = false;
        let batch = rewrite.then(crate::services::dl::BatchDestinations::default);
        self.run_download_to(req, DownloadTarget::File(batch.as_ref()), None, cancel)
            .await
    }

    // A rename may have succeeded before the sync or completion write failed.
    // Only reconcile the original file, under the same lock as publication.
    async fn retry_publication(
        &self,
        id: TransferId,
        req: &KernelDownloadRequest,
        cancel: &CancelToken,
    ) -> Result<Option<KernelDownloadResult>, EngineError> {
        let Some(task) = self.get_task(id).await? else {
            return Ok(None);
        };
        let destination = req.base_dir.join(&req.relative_path);
        if !task.bitmap.is_complete()
            || task.destination.as_ref() != Some(&destination)
            || task.media.as_ref() != Some(&req.media)
        {
            return Ok(None);
        }
        let _lock = crate::disk::acquire_destination_lock(&destination, cancel).await?;
        let total_bytes = task.bitmap.total_size();
        let verified = self
            .storage()
            .finish_published_download(task, tdl_core::now_unix_ms())
            .await?;
        Ok(verified.then_some(KernelDownloadResult {
            task_id: id,
            destination,
            total_bytes,
            resumed_bytes: total_bytes,
            mtime: None,
            sync_error: None,
        }))
    }

    pub(crate) async fn run_download_to(
        &self,
        req: KernelDownloadRequest,
        target: DownloadTarget<'_>,
        reviewed: Option<Arc<crate::services::dl::ReviewedDestination>>,
        cancel: CancelToken,
    ) -> Result<KernelDownloadResult, EngineError> {
        if cancel.is_cancelled() || self.inner.root_cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        self.validate_transfer_namespace(&req.namespace)?;
        let task_id = req.task_id.unwrap_or_default();

        let base_dir = req.base_dir.clone();
        let relative_path = req.relative_path.clone();
        let create_base_dir = req.create_base_dir;
        // A restart discards progress, but an interrupted legacy download
        // can still own a partial under its old <filename>.part name.
        let stored_staging = self
            .storage()
            .get_task(task_id)
            .await?
            .filter(|task| !task.state.is_terminal())
            .and_then(|task| task.staging_path);
        let (mut resolved_paths, has_part) = tokio::task::spawn_blocking(move || {
            let paths = crate::disk::resolve_download_paths_for_resume(
                &base_dir,
                &relative_path,
                task_id,
                create_base_dir,
                stored_staging.as_deref(),
            )?;
            let exists = paths.part_path.as_path().try_exists()?;
            // A missing legacy partial has no bytes to resume. Avoid creating
            // a new partial under the old user-visible name.
            if !exists && stored_staging.as_deref() == Some(paths.part_path.as_path()) {
                let fresh =
                    crate::disk::resolve_download_paths(&base_dir, &relative_path, task_id, false)?;
                let present = fresh.part_path.as_path().try_exists()?;
                return Ok::<_, EngineError>((fresh, present));
            }
            Ok((paths, exists))
        })
        .await
        .map_err(|e| EngineError::Io(format!("resolve download paths task panicked: {e}")))??;
        let paths_for_reg = resolved_paths.clone();
        let pause_on_cancel = req.pause_on_cancel;
        let (rewrite_engine, temporary) = match target {
            DownloadTarget::File(rewrite) => (rewrite.map(|batch| (self, batch)), false),
            DownloadTarget::CloneStage => (None, true),
        };
        self.run_tracked_task(
            task_id,
            req.namespace.clone(),
            cancel,
            Some(&paths_for_reg),
            pause_on_cancel,
            |ctrl, claim_tracker| async move {
                // Register first so an idle cancellation cannot race a staging lock.
                let _reservation = if has_part {
                    Some(
                        self.reserve_existing_partial(task_id, &mut resolved_paths)
                            .await?,
                    )
                } else {
                    None
                };
                // Reserving a legacy partial can replace the entire path pair.
                resolved_paths.reviewed = reviewed;
                resolved_paths.temporary = temporary;
                self.inner
                    .kernel
                    .execute_download(
                        req,
                        task_id,
                        resolved_paths,
                        rewrite_engine,
                        ctrl,
                        claim_tracker,
                    )
                    .await
            },
        )
        .await
    }

    /// Executes a kernel chunked upload with streaming bounded disk reads and persistent progress.
    pub async fn run_upload(
        &self,
        req: KernelUploadRequest,
        cancel: CancelToken,
    ) -> Result<UploadedFileHandle, EngineError> {
        self.run_checked_upload(req, None, cancel).await
    }

    pub(crate) async fn run_checked_upload(
        &self,
        mut req: KernelUploadRequest,
        checks: Option<crate::scheduler::UploadChecks>,
        cancel: CancelToken,
    ) -> Result<UploadedFileHandle, EngineError> {
        self.validate_transfer_namespace(&req.namespace)?;
        let task_id = req.task_id.unwrap_or_default();
        req.task_id = Some(task_id);
        let pause_on_cancel = req.pause_on_cancel;
        self.run_tracked_task(
            task_id,
            req.namespace.clone(),
            cancel,
            None,
            pause_on_cancel,
            |ctrl, claim_tracker| {
                self.inner
                    .kernel
                    .execute_upload(req, checks, ctrl, claim_tracker)
            },
        )
        .await
    }

    async fn run_tracked_task<F, Fut, T>(
        &self,
        task_id: TransferId,
        namespace: tdl_core::Namespace,
        cancel: CancelToken,
        paths: Option<&StagingPaths>,
        pause_on_cancel: bool,
        op: F,
    ) -> Result<T, EngineError>
    where
        F: FnOnce(Arc<TaskControl>, Arc<ClaimTracker>) -> Fut,
        Fut: std::future::Future<Output = Result<T, EngineError>>,
    {
        let task_cancel = self.inner.root_cancel.child_token();
        let ctrl = Arc::new(TaskControl {
            cancel: task_cancel.clone(),
            requested_control: AtomicU8::new(CTRL_NONE),
        });
        let mut registration =
            ActiveTaskGuard::register(&self.inner, task_id, Arc::clone(&ctrl), paths, &cancel)
                .await?;

        let claim_tracker = Arc::clone(&registration.claim);
        registration.pause_on_drop = pause_on_cancel;
        let mut res = {
            let mut op = std::pin::pin!(async {
                registration.transfer_lock = Some(
                    self.acquire_transfer_locks(&namespace, &ctrl.cancel)
                        .await?,
                );
                op(Arc::clone(&ctrl), Arc::clone(&claim_tracker)).await
            });
            tokio::select! {
                res = op.as_mut() => res,
                () = cancel.cancelled() => {
                    // Let the transfer persist its paused or canceled state before returning.
                    task_cancel.cancel();
                    op.await
                }
            }
        };
        let mut phase = claim_tracker.phase();
        if phase == ClaimPhase::Unclaimed {
            if let Some((to, reason, transition_guard)) = registration.release_unclaimed(&ctrl) {
                match self
                    .set_idle_task_state(task_id, to, reason, transition_guard, Some(&namespace))
                    .await
                {
                    // The runner never claimed a row. Another process may own it or
                    // the preflight may have failed before one was created.
                    Ok(()) | Err(EngineError::NotFound(_) | EngineError::InvalidState(..)) => {}
                    Err(err) => return Err(err),
                }
            }
            return res;
        }
        let mut check_err = res.is_err();
        let is_canceled_err = matches!(&res, Err(EngineError::Canceled));
        let mut finalized_forced = false;
        loop {
            let forced = ctrl.requested_control.load(Ordering::Acquire) == CTRL_CANCEL;
            if (forced && !finalized_forced) || check_err {
                match self
                    .finalize_canceled_task(
                        task_id,
                        phase,
                        forced,
                        is_canceled_err,
                        ctrl.effective_pause_on_cancel(pause_on_cancel),
                        registration.held_keys(),
                    )
                    .await
                {
                    Ok(next) => phase = next,
                    Err(err) => {
                        self.bus().emit(crate::EngineEvent::Error {
                            task_id: Some(task_id),
                            message: err.to_string(),
                            retryable: err.is_retryable(),
                        });
                        if !matches!(res, Err(EngineError::Storage(_))) {
                            res = Err(err);
                        }
                    }
                }
                check_err = false;
                finalized_forced |= forced;
            }
            if registration.try_release(&ctrl, finalized_forced) {
                break;
            }
        }
        res
    }

    async fn finalize_canceled_task(
        &self,
        task_id: TransferId,
        phase: ClaimPhase,
        forced: bool,
        is_canceled_err: bool,
        pause_on_cancel: bool,
        held_keys: &[DestCollisionKey],
    ) -> Result<ClaimPhase, EngineError> {
        let from = match phase {
            ClaimPhase::Settled(TransferState::Canceled) => {
                if let Some(task) = self.inner.storage.get_task(task_id).await? {
                    self.discard_canceled_staging(&task, held_keys).await;
                }
                return Ok(phase);
            }
            ClaimPhase::Settled(state @ (TransferState::Paused | TransferState::Failed))
                if forced =>
            {
                state
            }
            ClaimPhase::Active if forced || is_canceled_err => {
                let Some(task) = self.inner.storage.get_task(task_id).await? else {
                    return Ok(phase);
                };
                if !task.state.is_active() {
                    return Ok(phase);
                }
                task.state
            }
            _ => return Ok(phase),
        };
        let (target, reason) = crate::scheduler::cancellation_target(pause_on_cancel);
        let outcome = self
            .inner
            .kernel
            .persist_transition_if(task_id, from, target, Some(reason.into()))
            .await?;
        let TaskStateUpdateOutcome::Updated(updated) = outcome else {
            return Ok(phase);
        };
        self.discard_canceled_staging(&updated, held_keys).await;
        Ok(ClaimPhase::Settled(target))
    }
}
