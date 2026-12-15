mod download;
pub(crate) mod download_common;
mod download_known;
mod download_stream;
mod resume;
mod upload;

pub use resume::plan_gap_chunks;
pub(crate) use resume::{now_unix_ms, same_download_payload, select_matching_media};
pub(crate) use upload::{UploadChecks, select_upload_part_size};

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tdl_core::{MediaDescriptor, Namespace, TransferId, TransferKind, TransferState, TransferTask};
use tdl_protocol::UploadedFileDescriptor;
use tdl_storage::{StorageHandle, TaskClaimOutcome, TaskClaimSpec, TaskStateUpdateOutcome};

use crate::config::EngineConfig;
use crate::engine::{ClaimTracker, TaskControl};
use crate::error::EngineError;
use crate::events::{EngineEvent, TaskProgressSnapshot};
use crate::pool::{DcPoolCoordinator, TaskSlotPermit};
use crate::takeout::TakeoutLease;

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

pub(super) fn validate_existing_for_start(
    existing: Option<&TransferTask>,
    kind: TransferKind,
    namespace: &Namespace,
    restart: bool,
) -> Result<(), EngineError> {
    let Some(task) = existing else {
        return Ok(());
    };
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
    Ok(())
}

pub(super) fn sync_task_state_fields(dst: &mut TransferTask, src: &TransferTask) {
    dst.state = src.state;
    dst.attempt = src.attempt;
    dst.rate_limit_until_ms = src.rate_limit_until_ms;
    dst.updated_at_ms = src.updated_at_ms;
    dst.last_error.clone_from(&src.last_error);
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
        validate_existing_for_start(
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

    /// Stores `task_id` moving from `from` to `to`, walking through `via` in the same
    /// transaction, and announces the change with `reason`. A task that ends up paused, canceled
    /// or failed also keeps `reason` as its last error; `rate_limit_until_ms` only applies to
    /// `WaitingRateLimit`. An upload that ends for good drops its resume state.
    pub(crate) async fn persist_transition(
        &self,
        task_id: TransferId,
        from: TransferState,
        via: &[TransferState],
        to: TransferState,
        reason: Option<String>,
        rate_limit_until_ms: Option<i64>,
    ) -> Result<TransferTask, EngineError> {
        let last_error = last_error_for_transition(to, &reason);
        let now_ms = now_unix_ms();
        let task = self
            .storage
            .update_task_state_via(task_id, via, to, last_error, rate_limit_until_ms, now_ms)
            .await?;
        self.emit_state_changed(task_id, from, to, reason, now_ms);
        Ok(task)
    }

    /// Like [`Self::persist_transition`], but verifies `task.state == expected_from` inside
    /// SQLite's `BEGIN IMMEDIATE` transaction and only emits `TaskStateChanged` when the
    /// conditional transition commits.
    pub(crate) async fn persist_transition_if(
        &self,
        task_id: TransferId,
        expected_from: TransferState,
        via: &[TransferState],
        to: TransferState,
        reason: Option<String>,
        rate_limit_until_ms: Option<i64>,
    ) -> Result<TaskStateUpdateOutcome, EngineError> {
        let last_error = last_error_for_transition(to, &reason);
        let now_ms = now_unix_ms();
        let outcome = self
            .storage
            .update_task_state_if(
                task_id,
                expected_from,
                via,
                to,
                last_error,
                rate_limit_until_ms,
                now_ms,
            )
            .await?;
        if matches!(outcome, TaskStateUpdateOutcome::Updated(_)) {
            self.emit_state_changed(task_id, expected_from, to, reason, now_ms);
        }
        Ok(outcome)
    }

    fn emit_state_changed(
        &self,
        task_id: TransferId,
        from: TransferState,
        to: TransferState,
        reason: Option<String>,
        at_ms: i64,
    ) {
        self.pool.bus().emit(EngineEvent::TaskStateChanged {
            task_id,
            from: Some(from),
            to,
            reason,
            at_ms,
        });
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
                self.pool.bus().begin_attempt(
                    &task,
                    prev_state,
                    total_bytes.unwrap_or(0),
                    destination,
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

    pub(super) async fn clear_rate_limit_and_flush(
        &self,
        task: &mut TransferTask,
    ) -> Result<(), EngineError> {
        match self
            .persist_transition_if(
                task.id,
                TransferState::WaitingRateLimit,
                &[],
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
        let (target, reason) = if pause_on_cancel {
            (TransferState::Paused, "paused by cancellation")
        } else {
            (TransferState::Canceled, "canceled")
        };
        let prev = task.state;
        let via: &[TransferState] = if prev == TransferState::Failed {
            &[TransferState::Queued]
        } else {
            &[]
        };
        if !prev.is_terminal() && prev != target {
            match self
                .persist_transition(task.id, prev, via, target, Some(reason.to_string()), None)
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
        // A paused task cannot fail directly; it goes through Queued.
        let via: &[TransferState] = if prev == TransferState::Paused {
            &[TransferState::Queued]
        } else {
            &[]
        };
        *task = self
            .persist_transition(
                task.id,
                prev,
                via,
                TransferState::Failed,
                Some(reason.to_string()),
                None,
            )
            .await?;
        Ok(())
    }
}
