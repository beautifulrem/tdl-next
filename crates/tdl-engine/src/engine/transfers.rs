use std::collections::hash_map::Entry;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use tdl_core::{TransferId, TransferKind, TransferState, TransferTask};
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
use crate::transfer_lock::TransferLocks;

pub(crate) struct ActiveDownloadPathsGuard {
    inner: Arc<EngineInner>,
    keys: Vec<DestCollisionKey>,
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
                let mut tasks = inner.active_tasks.lock().unwrap_or_else(|e| e.into_inner());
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
    fn try_reserve_staging_path(&self, key: DestCollisionKey) -> Option<ActiveDownloadPathsGuard> {
        let mut active = self
            .inner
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
        self.run_download_with_rewrite(req, None, cancel).await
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
        let rewrite = self
            .inner
            .storage
            .get_app_metadata(&format!("download_rewrite:{id}"))
            .await?
            .as_deref()
            == Some("true");
        req.restart = false;
        req.overwrite = false;
        let batch = rewrite.then(crate::services::dl::BatchDestinations::default);
        self.run_download_with_rewrite(req, batch.as_ref(), cancel)
            .await
    }

    pub(crate) async fn run_download_with_rewrite(
        &self,
        req: KernelDownloadRequest,
        rewrite: Option<&crate::services::dl::BatchDestinations>,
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
        let rewrite_engine = rewrite.map(|batch| (self, batch));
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
        match phase {
            ClaimPhase::Unclaimed | ClaimPhase::Settled(TransferState::Completed) => Ok(phase),
            ClaimPhase::Settled(TransferState::Canceled) => {
                if let Some(t) = self.inner.storage.get_task(task_id).await?
                    && t.state == TransferState::Canceled
                {
                    self.discard_staging(&t, held_keys).await;
                }
                Ok(phase)
            }
            ClaimPhase::Settled(settled) => {
                if !forced {
                    return Ok(phase);
                }
                let via: &[TransferState] = if settled == TransferState::Failed {
                    &[TransferState::Queued]
                } else {
                    &[]
                };
                if let TaskStateUpdateOutcome::Updated(updated) = self
                    .inner
                    .kernel
                    .persist_transition_if(
                        task_id,
                        settled,
                        via,
                        TransferState::Canceled,
                        Some("canceled".into()),
                        None,
                    )
                    .await?
                {
                    self.discard_staging(&updated, held_keys).await;
                    return Ok(ClaimPhase::Settled(TransferState::Canceled));
                }
                Ok(phase)
            }
            ClaimPhase::Active => {
                let Some(t) = self.inner.storage.get_task(task_id).await? else {
                    return Ok(phase);
                };
                if !t.state.is_active() {
                    return Ok(phase);
                }
                let (target, reason) = if forced {
                    (TransferState::Canceled, "canceled")
                } else if is_canceled_err {
                    if pause_on_cancel {
                        (TransferState::Paused, "paused by cancellation")
                    } else {
                        (TransferState::Canceled, "canceled")
                    }
                } else {
                    return Ok(phase);
                };
                if let TaskStateUpdateOutcome::Updated(updated) = self
                    .inner
                    .kernel
                    .persist_transition_if(task_id, t.state, &[], target, Some(reason.into()), None)
                    .await?
                {
                    if target == TransferState::Canceled {
                        self.discard_staging(&updated, held_keys).await;
                    }
                    return Ok(ClaimPhase::Settled(target));
                }
                Ok(phase)
            }
        }
    }
}

impl EngineHandle {
    async fn reserve_existing_partial(
        &self,
        id: TransferId,
        paths: &mut StagingPaths,
    ) -> Result<
        (
            crate::transfer_lock::ItemLock,
            Option<ActiveDownloadPathsGuard>,
        ),
        EngineError,
    > {
        let part = paths.part_path.as_path().to_owned();
        let lock = tokio::task::spawn_blocking(move || {
            crate::disk::try_acquire_destination_lock(&part)?.ok_or_else(|| {
                EngineError::InvalidInput(format!(
                    "staging path '{}' is already in use",
                    part.display()
                ))
            })
        })
        .await
        .map_err(|e| EngineError::Io(e.to_string()))??;
        let part = paths.part_path.as_path();
        if !self.is_another_output(id, part).await?
            && (is_private_staging(id, part) || self.can_use_legacy_partial(id, part).await?)
        {
            return Ok((lock, None));
        }

        // Leave a shared or replaced partial alone and use the private name.
        let base = paths.final_path.base_dir().to_owned();
        let relative = paths.final_path.relative_path().to_owned();
        let fresh = tokio::task::spawn_blocking(move || {
            let fresh = crate::disk::resolve_download_paths(&base, &relative, id, false)?;
            if fresh.part_path.as_path().try_exists()? {
                return Err(EngineError::UnsafePath(
                    "staging path is another download's destination".into(),
                ));
            }
            Ok(fresh)
        })
        .await
        .map_err(|e| EngineError::Io(e.to_string()))??;
        let guard = self.try_reserve_download_path(fresh.part_path.as_path())?;
        *paths = fresh;
        Ok((lock, Some(guard)))
    }

    async fn can_use_legacy_partial(
        &self,
        id: TransferId,
        path: &Path,
    ) -> Result<bool, EngineError> {
        let key = dest_collision_key(path);
        if self
            .storage()
            .list_unfinished_tasks(None)
            .await?
            .iter()
            .any(|other| {
                other.id != id
                    && other
                        .staging_path
                        .as_deref()
                        .is_some_and(|p| dest_collision_key(p) == key)
            })
        {
            return Ok(false);
        }
        self.legacy_partial_matches(id, path).await
    }

    async fn legacy_partial_matches(
        &self,
        id: TransferId,
        path: &Path,
    ) -> Result<bool, EngineError> {
        // A shared, user-visible name and a matching length cannot establish
        // ownership. Reconciliation also clears the CRC on a mismatch.
        let Some((bitmap, Some(crc))) = self.storage().get_bitmap_with_crc(id).await? else {
            return Ok(false);
        };
        if !bitmap.contains_range(0, bitmap.total_size().min(4096)) {
            return Ok(false);
        }
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || {
            tdl_storage::try_validate_part_for_resume(&path, &bitmap, Some(crc))
        })
        .await
        .map_err(|e| EngineError::Io(format!("validate legacy partial: {e}")))?
        .map_err(EngineError::from)
    }

    async fn is_another_output(&self, id: TransferId, path: &Path) -> Result<bool, EngineError> {
        let key = dest_collision_key(path);
        Ok(self
            .storage()
            .other_part_destinations(id)
            .await?
            .iter()
            .any(|dest| dest_collision_key(dest) == key))
    }

    /// Deletes a canceled download's `.part`: a terminal task can never resume it, and startup
    /// reconciliation skips terminal tasks, so the (possibly preallocated) file would stay forever.
    /// Kept when another unfinished task or active in-process download stages into it.
    pub(super) async fn discard_staging(
        &self,
        task: &TransferTask,
        held_keys: &[DestCollisionKey],
    ) {
        if task.kind != TransferKind::Download {
            return;
        }
        let Some(part) = task.staging_path.as_deref() else {
            return;
        };
        let part_key = dest_collision_key(part);
        // Reserve `part_key` across `list_tasks` and `remove_file` unless the caller already holds
        // it, so a concurrent `run_download` cannot open this `.part` file and lose it mid-write.
        let _reservation = if held_keys.contains(&part_key) {
            None
        } else {
            let Some(guard) = self.try_reserve_staging_path(part_key.clone()) else {
                return;
            };
            Some(guard)
        };
        // A previously paused transfer can have lost its partial file to a
        // later download with that exact final name. Check under its path lock.
        let path = part.to_path_buf();
        let Ok(Some((safe, lock))) = tokio::task::spawn_blocking(move || {
            let parent = path.parent()?;
            let safe =
                tdl_core::SafePath::resolve_contained(parent, Path::new(path.file_name()?)).ok()?;
            if !staging_parent_matches(parent, safe.base_dir()) {
                return None;
            }
            let lock = crate::disk::try_acquire_destination_lock(safe.as_path()).ok()??;
            Some((safe, lock))
        })
        .await
        else {
            return;
        };
        if self
            .is_another_output(task.id, safe.as_path())
            .await
            .unwrap_or(true)
        {
            return;
        }
        if !is_private_staging(task.id, part) {
            let legacy = task.destination.as_deref().is_some_and(|dest| {
                part.extension().is_some_and(|ext| ext == "part")
                    && part.file_stem() == dest.file_name()
                    && dest
                        .parent()
                        .is_some_and(|parent| staging_parent_matches(parent, safe.base_dir()))
            });
            if !legacy
                || !self
                    .legacy_partial_matches(task.id, safe.as_path())
                    .await
                    .unwrap_or(false)
            {
                return;
            }
        }
        let shared = self
            .inner
            .storage
            .list_unfinished_tasks(None)
            .await
            .map_or(true, |tasks| {
                tasks.iter().any(|t| {
                    t.staging_path
                        .as_deref()
                        .is_some_and(|p| dest_collision_key(p) == part_key)
                })
            });
        if !shared {
            let _ = tokio::task::spawn_blocking(move || {
                let _guard = lock;
                safe.remove_existing_file_checked()
            })
            .await;
        }
    }
}

fn is_private_staging(id: TransferId, part: &Path) -> bool {
    part.file_name().and_then(|s| s.to_str()) == Some(crate::disk::private_part_name(id).as_str())
}

/// New tasks store canonical paths. Legacy paths may use the system temp directory's
/// spelling, but must never follow a redirected download subdirectory.
fn staging_parent_matches(recorded: &Path, resolved: &Path) -> bool {
    if recorded == resolved {
        return true;
    }
    #[cfg(target_os = "macos")]
    if ["/var", "/tmp", "/etc"]
        .iter()
        .any(|root| recorded.starts_with(root))
    {
        return resolved.strip_prefix("/private").ok() == recorded.strip_prefix("/").ok();
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        // canonicalize may expand short names and add the verbatim path prefix.
        // Check every component for reparse points before accepting that spelling.
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        return recorded.is_absolute()
            && recorded.ancestors().all(|component| {
                std::fs::symlink_metadata(component).is_ok_and(|meta| {
                    meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                })
            })
            && std::fs::canonicalize(recorded).is_ok_and(|p| p == resolved);
    }
    #[cfg(not(windows))]
    false
}
