use super::{
    ActiveTaskEntry, CTRL_CANCEL, CTRL_PAUSE, EngineHandle, RetryKeyGuard, TaskControl,
    TaskTransitionGuard, dest_collision_key,
};
use crate::EngineError;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tdl_core::{TransferId, TransferState, TransferTask};
use tdl_storage::TaskStateUpdateOutcome;
use tokio::sync::watch;

impl EngineHandle {
    /// Loads a persisted task belonging to the open account.
    pub async fn get_task(&self, id: TransferId) -> Result<Option<TransferTask>, EngineError> {
        let task = self.inner.storage.get_task(id).await?;
        self.ensure_current_session().await?;
        if let Some(task) = &task {
            self.validate_transfer_namespace(&task.namespace)?;
        }
        Ok(task)
    }

    /// Pauses an active or queued task so it can be resumed later.
    pub async fn pause_task(&self, id: TransferId) -> Result<(), EngineError> {
        self.control_task(id, Some(false), TransferState::Paused, "paused")
            .await
    }

    /// Marks a `Paused` or `Failed` task back to `Queued` so it is eligible for resumption.
    pub async fn resume_task(&self, id: TransferId) -> Result<(), EngineError> {
        self.control_task(id, None, TransferState::Queued, "resumed")
            .await
    }

    /// Permanently cancels a task (transitioning to `Canceled`).
    pub async fn cancel_task(&self, id: TransferId) -> Result<(), EngineError> {
        self.control_task(id, Some(true), TransferState::Canceled, "canceled")
            .await
    }

    async fn control_task(
        &self,
        id: TransferId,
        stop_if_running: Option<bool>,
        to: TransferState,
        reason: &str,
    ) -> Result<(), EngineError> {
        self.ensure_running()?;
        // A registered runner may not have created a row yet.
        let namespace = self.get_task(id).await?.map_or_else(
            || self.config().app.namespace.clone(),
            |task| task.namespace,
        );
        let Some(guard) = self
            .lock_task_for_control(id, stop_if_running, Some(&namespace))
            .await?
        else {
            return Ok(());
        };
        self.set_idle_task_state(id, to, reason, guard, Some(&namespace))
            .await
    }

    /// Permanently cancels a task only if it is idle (neither active in-process nor persisted
    /// in an active state), returning [`EngineError::InvalidState`] if active or completed.
    pub(crate) async fn cancel_idle_task(&self, id: TransferId) -> Result<(), EngineError> {
        let Some(guard) = self.lock_task_for_control(id, None, None).await? else {
            return Ok(());
        };
        self.set_idle_task_state(id, TransferState::Canceled, "canceled", guard, None)
            .await
    }

    /// Coordinates task-control operations against concurrent in-process transfers and idle
    /// transitions on `id`:
    /// - If `id` is `Running` and `stop_if_running` is `Some(terminal)`, signals cancellation
    ///   (recording `CTRL_CANCEL` when `terminal` or `CTRL_PAUSE` otherwise) and returns `Ok(None)`.
    /// - If `id` is `Running` and `stop_if_running` is `None` (`resume_task`), rejects with
    ///   [`EngineError::InvalidState`].
    /// - If `id` is idle, claims an exclusive [`TaskTransitionGuard`] until the DB state update
    ///   completes, preventing concurrent `run_download`/`run_upload` startup races.
    async fn lock_task_for_control(
        &self,
        id: TransferId,
        stop_if_running: Option<bool>,
        namespace: Option<&tdl_core::Namespace>,
    ) -> Result<Option<TaskTransitionGuard>, EngineError> {
        enum Step<'a> {
            LockAccount(&'a tdl_core::Namespace),
            Guard(TaskTransitionGuard),
            Stop(Arc<TaskControl>),
            RejectActive,
            Wait(watch::Receiver<()>),
        }
        let mut locks = None;
        loop {
            let step = {
                let mut tasks = self
                    .inner
                    .transfers
                    .active_tasks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                match (tasks.entry(id), namespace) {
                    (Entry::Vacant(_), Some(ns)) if locks.is_none() => Step::LockAccount(ns),
                    (Entry::Vacant(entry), _) => {
                        let (done_tx, done_rx) = watch::channel(());
                        entry.insert(ActiveTaskEntry::Transitioning(done_rx));
                        Step::Guard(TaskTransitionGuard {
                            inner: Arc::clone(&self.inner),
                            task_id: id,
                            done: Some(done_tx),
                            _locks: locks.take(),
                        })
                    }
                    (Entry::Occupied(entry), _) => match entry.get() {
                        ActiveTaskEntry::Running(ctrl) => {
                            if let Some(terminal) = stop_if_running {
                                let req = if terminal { CTRL_CANCEL } else { CTRL_PAUSE };
                                ctrl.requested_control.fetch_max(req, Ordering::AcqRel);
                                Step::Stop(Arc::clone(ctrl))
                            } else {
                                Step::RejectActive
                            }
                        }
                        ActiveTaskEntry::Transitioning(rx) => Step::Wait(rx.clone()),
                    },
                }
            };
            match step {
                Step::LockAccount(ns) => {
                    // Never queue a stop signal behind the same lock the runner
                    // is waiting for. Lock idle rows in recovery's order, then
                    // recheck registration before taking the transition guard.
                    locks = Some(
                        self.acquire_transfer_locks(ns, &self.cancel_token())
                            .await?,
                    );
                }
                Step::Guard(guard) => return Ok(Some(guard)),
                Step::Stop(ctrl) => {
                    ctrl.cancel.cancel();
                    return Ok(None);
                }
                Step::RejectActive => {
                    let state = self
                        .inner
                        .storage
                        .get_task(id)
                        .await?
                        .map(|t| t.state)
                        .filter(|s| s.is_active() || *s == TransferState::Queued)
                        .unwrap_or(TransferState::Running);
                    return Err(EngineError::InvalidState(id, state));
                }
                Step::Wait(mut rx) => {
                    let _ = rx.changed().await;
                }
            }
        }
    }

    /// Moves a task that no transfer in this process is running to `to`, unless it is there.
    /// A persisted active state (`Resolving` / `Running` / `WaitingRateLimit`) is always rejected
    /// with [`EngineError::InvalidState`]: an in-process task is signaled via
    /// `lock_task_for_control`, and a persisted active row with no local runner may belong to
    /// another process — never write it.
    pub(super) async fn set_idle_task_state(
        &self,
        id: TransferId,
        to: TransferState,
        reason: &str,
        guard: TaskTransitionGuard,
        expected_namespace: Option<&tdl_core::Namespace>,
    ) -> Result<(), EngineError> {
        const MAX_STATE_RETRIES: usize = 8;
        for _ in 0..MAX_STATE_RETRIES {
            let task = self
                .inner
                .storage
                .get_task(id)
                .await?
                .ok_or_else(|| EngineError::NotFound(format!("task {id} not found")))?;
            if let Some(expected) = expected_namespace {
                if &task.namespace != expected {
                    return Err(EngineError::InvalidInput(format!(
                        "task {id} changed namespace"
                    )));
                }
                self.ensure_current_session().await?;
            }
            if task.state == to {
                return Ok(());
            }
            if task.state.is_active() {
                return Err(EngineError::InvalidState(id, task.state));
            }
            let via: &[TransferState] =
                if task.state == TransferState::Failed && to == TransferState::Canceled {
                    &[TransferState::Queued]
                } else if task.can_transition_to(to) {
                    &[]
                } else {
                    return Err(EngineError::InvalidState(id, task.state));
                };
            match self
                .inner
                .kernel
                .persist_transition_if(id, task.state, via, to, Some(reason.to_string()), None)
                .await?
            {
                TaskStateUpdateOutcome::Updated(_) => {
                    // Hold `guard` across `discard_staging` so concurrent restarts, cancellations,
                    // and `shutdown()` wait until `.part` removal and path reservation finish.
                    // The CAS above only ever transitions a non-active row to terminal Canceled,
                    // so it is safe to release staging here.
                    if to == TransferState::Canceled {
                        self.discard_staging(&task, &[]).await;
                    }
                    drop(guard);
                    return Ok(());
                }
                TaskStateUpdateOutcome::StateMismatch(actual) => {
                    if actual == to {
                        return Ok(());
                    }
                    if actual.is_active() {
                        return Err(EngineError::InvalidState(id, actual));
                    }
                }
            }
        }
        let current = self
            .inner
            .storage
            .get_task(id)
            .await?
            .map_or(TransferState::Canceled, |t| t.state);
        Err(EngineError::InvalidState(id, current))
    }

    pub(crate) fn acquire_retry_key(
        &self,
        key: String,
        det_id: TransferId,
    ) -> Result<RetryKeyGuard, EngineError> {
        let mut keys = self
            .inner
            .transfers
            .active_retry_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !keys.insert(key.clone()) {
            return Err(EngineError::InvalidInput(format!(
                "task {det_id} already has an active transfer in progress"
            )));
        }
        Ok(RetryKeyGuard {
            inner: Arc::clone(&self.inner),
            key,
        })
    }

    pub(crate) fn is_task_active_in_process(&self, task_id: TransferId) -> bool {
        self.inner
            .transfers
            .active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&task_id)
    }

    pub(crate) fn is_download_path_active(&self, path: &std::path::Path) -> bool {
        self.inner
            .transfers
            .active_download_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&dest_collision_key(path))
    }

    /// Cooperatively cancels all active in-flight transfers.
    ///
    /// Only the transfers running at the time of the call are canceled: the engine stays usable,
    /// so transfers started afterwards run normally. [`Self::shutdown`] is what stops the engine.
    pub fn cancel_all(&self) {
        let controls: Vec<Arc<TaskControl>> = self
            .inner
            .transfers
            .active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter_map(|entry| match entry {
                ActiveTaskEntry::Running(ctrl) => Some(Arc::clone(ctrl)),
                ActiveTaskEntry::Transitioning(_) => None,
            })
            .collect();
        for ctrl in controls {
            ctrl.cancel.cancel();
        }
    }
}
