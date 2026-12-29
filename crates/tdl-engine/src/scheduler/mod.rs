mod download;
pub(crate) mod download_common;
mod download_known;
mod download_stream;
mod resume;
pub(crate) mod retry;
mod upload;

pub use resume::plan_gap_chunks;
pub(crate) use resume::select_matching_media;
pub(crate) use upload::{UploadChecks, select_upload_part_size};

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tdl_core::{MediaDescriptor, Namespace, TransferId, TransferKind, TransferState, TransferTask};
use tdl_protocol::UploadedFileDescriptor;
use tdl_storage::{
    StorageHandle, TaskClaimOutcome, TaskClaimPrecondition, TaskClaimSpec, TaskStateUpdateOutcome,
};

use crate::config::EngineConfig;
use crate::engine::{ClaimTracker, TaskControl};
use crate::error::EngineError;
use crate::events::{EngineEvent, TaskProgressSnapshot};
use crate::pool::{DcPoolCoordinator, TaskSlotPermit};
use crate::takeout::TakeoutLease;

/// Transfer rate and ETA excluding bytes that were already present when the transfer
/// started: `bps` counts only bytes moved since `started_at`, so resumed transfers report
/// their real rate instead of an inflated average. ETA is `None` once done or when the
/// rate is zero.
fn rate_and_eta(
    bytes_done: u64,
    resumed_bytes: u64,
    total_bytes: u64,
    elapsed_secs: f64,
) -> (u64, Option<u64>) {
    let elapsed_secs = elapsed_secs.max(0.001);
    let newly_transferred = bytes_done.saturating_sub(resumed_bytes);
    let bps = (newly_transferred as f64 / elapsed_secs) as u64;
    let eta = (bps > 0 && bytes_done < total_bytes).then(|| (total_bytes - bytes_done) / bps);
    (bps, eta)
}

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
    /// Leaves a canceled upload `Paused` so it can resume; `false` cancels it for good, for a
    /// source that will not outlive the call (such as a staged copy).
    pub pause_on_cancel: bool,
}

/// Result returned on successful chunked upload completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedFileHandle {
    pub task_id: TransferId,
    pub descriptor: UploadedFileDescriptor,
    pub total_bytes: u64,
}

pub(super) struct FinalizedDownload {
    pub(super) result: KernelDownloadResult,
    pub(super) final_progress: TaskProgressSnapshot,
}

/// A fully transferred `.part` file not yet published to its destination, so `--rewrite-ext`
/// can sniff the complete bytes and publish directly at the rewritten name.
pub(super) struct StagedDownload {
    writer: crate::disk::BoundedDiskWriter,
    final_progress: TaskProgressSnapshot,
    resumed_bytes: u64,
    mtime: Option<i32>,
}

pub(super) struct ActiveWorkerGuard<'a>(pub(super) &'a AtomicU64);

impl Drop for ActiveWorkerGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Validate ownership even on restart, then pin a resume to the row we just read.
fn claim_precondition(
    existing: Option<&TransferTask>,
    kind: TransferKind,
    namespace: &Namespace,
    restart: bool,
) -> Result<TaskClaimPrecondition, EngineError> {
    if let Some(task) = existing {
        if task.kind != kind || &task.namespace != namespace {
            return Err(EngineError::InvalidInput(format!(
                "task {} is not a {kind} task in namespace '{namespace}'",
                task.id
            )));
        }
        if task.state.is_active() {
            return Err(EngineError::InvalidInput(format!(
                "task {} already has an active transfer in progress",
                task.id
            )));
        }
        if !restart && task.state.is_terminal() {
            return Err(EngineError::InvalidState(task.id, task.state));
        }
    }
    Ok(if restart {
        TaskClaimPrecondition::Any
    } else {
        TaskClaimPrecondition::for_resume(existing)
    })
}

pub(super) fn sync_task_state_fields(dst: &mut TransferTask, src: &TransferTask) {
    dst.state = src.state;
    dst.attempt = src.attempt;
    dst.rate_limit_until_ms = src.rate_limit_until_ms;
    dst.updated_at_ms = src.updated_at_ms;
    dst.last_error.clone_from(&src.last_error);
}

pub(crate) fn cancellation_target(pause: bool) -> (TransferState, &'static str) {
    if pause {
        (TransferState::Paused, "paused by cancellation")
    } else {
        (TransferState::Canceled, "canceled")
    }
}

// These pairs have no direct edge. The queued hop stays in the transaction
// so observers only see the final state.
fn intermediate_states(from: TransferState, to: TransferState) -> &'static [TransferState] {
    use TransferState::{Canceled, Failed, Paused, Queued};
    match (from, to) {
        (Failed, Paused | Canceled) | (Paused, Failed) => &[Queued],
        _ => &[],
    }
}

fn last_error_for_transition(to: TransferState, reason: &Option<String>) -> Option<String> {
    matches!(
        to,
        TransferState::Paused | TransferState::Canceled | TransferState::Failed
    )
    .then(|| reason.clone())
    .flatten()
}

/// Stateless transfer execution kernel coordinating chunk planning, DC lanes,
/// adaptive concurrency, error recovery, disk I/O, and SQLite persistence.
#[derive(Debug, Clone)]
pub(crate) struct TransferKernel {
    pub(super) config: EngineConfig,
    pub(super) storage: StorageHandle,
    pub(super) pool: Arc<DcPoolCoordinator>,
}

pub(super) struct ClaimRequest<'a> {
    pub initial_id: TransferId,
    pub kind: TransferKind,
    pub namespace: &'a Namespace,
    pub restart: bool,
    pub known_total: Option<u64>,
    pub destination: Option<PathBuf>,
    pub pause_on_cancel: bool,
}

impl TransferKernel {
    /// Creates a new [`TransferKernel`].
    pub(crate) fn new(
        config: EngineConfig,
        storage: StorageHandle,
        pool: Arc<DcPoolCoordinator>,
    ) -> Self {
        Self {
            config,
            storage,
            pool,
        }
    }

    /// Pre-validates task ownership, acquires a concurrency slot, claims the task with
    /// optimistic concurrency retries, and settles immediately if canceled before work begins.
    pub(super) async fn acquire_slot_and_claim<T, F, Fut>(
        &self,
        claim: ClaimRequest<'_>,
        ctrl: &TaskControl,
        claim_tracker: &ClaimTracker,
        mut prepare: F,
    ) -> Result<(TaskSlotPermit, TransferTask, T), EngineError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<(TaskClaimSpec, T), EngineError>>,
    {
        let cancel = &ctrl.cancel;
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let existing_precheck = self.storage.get_task(claim.initial_id).await?;
        claim_precondition(
            existing_precheck.as_ref(),
            claim.kind,
            claim.namespace,
            claim.restart,
        )?;
        let slot = self
            .pool
            .acquire_task_slot(claim.known_total, cancel)
            .await?;
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }

        const MAX_CLAIM_RETRIES: usize = 4;
        let mut claimed = None;
        for _ in 0..MAX_CLAIM_RETRIES {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let (claim_spec, meta) = prepare().await?;
            if let Some(task) = self
                .claim_transfer_task(
                    claim_spec,
                    claim.known_total,
                    claim.destination.clone(),
                    claim_tracker,
                )
                .await?
            {
                claimed = Some((task, meta));
                break;
            }
        }
        let (mut task, meta) = claimed.ok_or_else(|| {
            let label = match claim.kind {
                TransferKind::Download => "download",
                TransferKind::Upload => "upload",
                TransferKind::Forward => "forward",
            };
            EngineError::InvalidInput(format!(
                "task {} changed concurrently before {label} claim could commit",
                claim.initial_id
            ))
        })?;
        if cancel.is_cancelled() {
            return self
                .handle_transfer_cancel(
                    &mut task,
                    ctrl.effective_pause_on_cancel(claim.pause_on_cancel),
                    claim_tracker,
                )
                .await;
        }
        Ok((slot, task, meta))
    }

    /// Stores a transition in one transaction, then announces the change with `reason`.
    /// Paused, canceled and failed tasks keep `reason` as their last error.
    /// Only `WaitingRateLimit` has a deadline. Terminal uploads drop their resume state.
    /// Shared workers pass their cancellation token for the event publication.
    /// The owner must still publish its final state after cancellation.
    pub(crate) async fn persist_transition(
        &self,
        task_id: TransferId,
        from: TransferState,
        to: TransferState,
        reason: Option<String>,
        rate_limit_until_ms: Option<i64>,
        worker: Option<&crate::CancelToken>,
    ) -> Result<TransferTask, EngineError> {
        let last_error = last_error_for_transition(to, &reason);
        let now_ms = self
            .pool
            .bus()
            .transition_time(task_id, tdl_core::now_unix_ms());
        let task = self
            .storage
            .update_task_state_via(
                task_id,
                intermediate_states(from, to),
                to,
                last_error,
                rate_limit_until_ms,
                now_ms,
            )
            .await?;
        self.pool.bus().emit_committed_transition(
            task_id,
            from,
            to,
            reason,
            task.updated_at_ms,
            worker,
        );
        Ok(task)
    }

    /// Like [`Self::persist_transition`], but verifies `task.state == expected_from` inside
    /// SQLite's `BEGIN IMMEDIATE` transaction and only emits `TaskStateChanged` when the
    /// conditional transition commits.
    pub(crate) async fn persist_transition_if(
        &self,
        task_id: TransferId,
        expected_from: TransferState,
        to: TransferState,
        reason: Option<String>,
        worker: Option<&crate::CancelToken>,
    ) -> Result<TaskStateUpdateOutcome, EngineError> {
        self.persist_transition_with_claim_if(task_id, expected_from, to, reason, false, worker)
            .await
    }

    /// Retain ownership while retiring an interrupted claim. Subscribers
    /// must only see its settled state if no runner consumed the claim.
    pub(crate) async fn persist_transition_with_claim_if(
        &self,
        task_id: TransferId,
        expected_from: TransferState,
        to: TransferState,
        reason: Option<String>,
        unannounced: bool,
        worker: Option<&crate::CancelToken>,
    ) -> Result<TaskStateUpdateOutcome, EngineError> {
        let bus = self.pool.bus();
        let write = || {
            self.storage.update_task_state_if(
                task_id,
                expected_from,
                intermediate_states(expected_from, to),
                to,
                last_error_for_transition(to, &reason),
                None,
                bus.transition_time(task_id, tdl_core::now_unix_ms()),
            )
        };
        let outcome = match write().await {
            Err(err) if unannounced => {
                // No worker can retry this stop. Keep the task and path guards
                // through one bounded retry of the same conditional transition.
                bus.warn(format!(
                    "Could not stop interrupted claim {task_id}: {err}. Retrying once."
                ));
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                write().await?
            }
            result => result?,
        };
        if let TaskStateUpdateOutcome::Updated(updated) = &outcome {
            if unannounced {
                bus.publish_attempt(
                    updated,
                    None,
                    updated.bitmap.total_size(),
                    updated.destination.clone(),
                    reason,
                );
            } else {
                bus.emit_committed_transition(
                    task_id,
                    expected_from,
                    to,
                    reason,
                    updated.updated_at_ms,
                    worker,
                );
            }
        }
        Ok(outcome)
    }

    /// Atomically claims `spec.task` into `TransferState::Running` inside a single SQLite
    /// `BEGIN IMMEDIATE` transaction, flips `claimed = true` immediately on success, and emits
    /// `TaskAdded` + `TaskStateChanged` so concurrent processes cannot double-claim or clobber
    /// an active transfer row. Returns `Ok(None)` when `spec.precondition` was stale.
    pub(super) async fn claim_transfer_task(
        &self,
        spec: TaskClaimSpec,
        total_bytes: Option<u64>,
        destination: Option<PathBuf>,
        claim_tracker: &ClaimTracker,
    ) -> Result<Option<TransferTask>, EngineError> {
        let id = spec.task.id;
        let kind = spec.task.kind;
        let namespace = spec.task.namespace.clone();
        let receipt = claim_tracker.begin_claim();
        let outcome = self
            .storage
            .claim_task_running_with_receipt(spec, Some(receipt))
            .await;
        // No await between consuming the reply and recording ownership.
        drop(claim_tracker.take_pending());
        match outcome? {
            TaskClaimOutcome::Claimed { prev_state, task } => {
                let task = *task;
                claim_tracker.mark_active();
                self.pool.bus().publish_attempt(
                    &task,
                    Some(prev_state),
                    total_bytes.unwrap_or(0),
                    destination,
                    None,
                );
                Ok(Some(task))
            }
            TaskClaimOutcome::WrongOwner => Err(EngineError::InvalidInput(format!(
                "task {id} is not a {kind} task in namespace '{namespace}'"
            ))),
            TaskClaimOutcome::AlreadyActive => Err(EngineError::InvalidInput(format!(
                "task {id} already has an active transfer in progress"
            ))),
            TaskClaimOutcome::Terminal(state) => Err(EngineError::InvalidState(id, state)),
            TaskClaimOutcome::Stale => Ok(None),
        }
    }

    // The following task transition also flushes pending chunks. Preserve the
    // original failure or cancellation while making a failed first attempt visible.
    async fn flush_interrupted_progress(&self, task_id: TransferId) {
        if let Err(error) = self.storage.flush().await {
            tracing::warn!(%task_id, %error, "could not flush interrupted transfer progress");
        }
    }

    pub(super) async fn clear_rate_limit_and_flush(
        &self,
        task: &mut TransferTask,
    ) -> Result<(), EngineError> {
        if task.state == TransferState::WaitingRateLimit {
            return self.reconcile_rate_limit_and_flush(task).await;
        }
        self.storage.flush().await?;
        Ok(())
    }

    /// At the stream boundary a stopped worker may already have queued a
    /// transition. Check inside the writer, behind any such command, even
    /// when the local state still says Running. Retain its attempt counter.
    pub(super) async fn reconcile_rate_limit_and_flush(
        &self,
        task: &mut TransferTask,
    ) -> Result<(), EngineError> {
        match self
            .persist_transition_if(
                task.id,
                TransferState::WaitingRateLimit,
                TransferState::Running,
                None,
                None,
            )
            .await?
        {
            TaskStateUpdateOutcome::Updated(updated) => sync_task_state_fields(task, &updated),
            TaskStateUpdateOutcome::StateMismatch(actual) => {
                task.state = actual;
                if let Some(stored) = self.storage.get_task(task.id).await? {
                    sync_task_state_fields(task, &stored);
                }
            }
        }
        self.storage.flush().await?;
        Ok(())
    }

    pub(super) async fn fail_task_and_emit(
        &self,
        task: &mut TransferTask,
        err: EngineError,
        claim_tracker: &ClaimTracker,
    ) -> EngineError {
        let err = match self.mark_task_failed(task, &err.to_string()).await {
            Ok(()) => {
                claim_tracker.mark_settled(task.state);
                err
            }
            Err(write_err) => EngineError::Storage(format!(
                "{err}; could not record failure for task {}: {write_err}",
                task.id
            )),
        };
        self.pool.bus().emit(EngineEvent::Error {
            task_id: Some(task.id),
            message: err.to_string(),
            retryable: err.is_retryable(),
        });
        err
    }

    pub(super) async fn handle_transfer_cancel<T>(
        &self,
        task: &mut TransferTask,
        pause_on_cancel: bool,
        claim_tracker: &ClaimTracker,
    ) -> Result<T, EngineError> {
        let (target, reason) = cancellation_target(pause_on_cancel);
        let prev = task.state;
        if !prev.is_terminal() && prev != target {
            match self
                .persist_transition(task.id, prev, target, Some(reason.to_string()), None, None)
                .await
            {
                Ok(updated) => *task = updated,
                Err(write_err) => {
                    let err = EngineError::Storage(format!(
                        "could not record {target} for task {}: {write_err}",
                        task.id
                    ));
                    return Err(self.fail_task_and_emit(task, err, claim_tracker).await);
                }
            }
        }
        claim_tracker.mark_settled(task.state);
        Err(EngineError::Canceled)
    }

    pub(super) async fn mark_task_failed(
        &self,
        task: &mut TransferTask,
        reason: &str,
    ) -> Result<(), EngineError> {
        let prev = task.state;
        if prev.is_terminal() || prev == TransferState::Failed {
            return Ok(());
        }
        *task = self
            .persist_transition(
                task.id,
                prev,
                TransferState::Failed,
                Some(reason.to_string()),
                None,
                None,
            )
            .await?;
        Ok(())
    }
}
