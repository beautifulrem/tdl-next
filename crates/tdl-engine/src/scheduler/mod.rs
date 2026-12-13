pub(crate) mod download_common;
mod download_known;
mod download_stream;
mod resume;
mod upload;

pub use resume::plan_gap_chunks;
pub(crate) use resume::{now_unix_ms, same_download_payload, select_matching_media};
pub(crate) use upload::{UploadChecks, select_upload_part_size};

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tdl_core::{
    ChunkBitmap, MediaDescriptor, Namespace, TransferId, TransferKind, TransferState, TransferTask,
};
use tdl_protocol::UploadedFileDescriptor;
use tdl_storage::{
    StorageHandle, TaskClaimOutcome, TaskClaimPrecondition, TaskClaimSpec, TaskStateUpdateOutcome,
};

use crate::config::EngineConfig;
use crate::disk::StagingPaths;
use crate::engine::{ClaimTracker, EngineHandle, TaskControl};
use crate::error::EngineError;
use crate::events::{EngineEvent, TaskProgressSnapshot};
use crate::pool::{DcPoolCoordinator, TaskSlotPermit};
use crate::services::dl::BatchDestinations;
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

async fn verify_download_paths(paths: &StagingPaths, overwrite: bool) -> Result<(), EngineError> {
    let paths_check = paths.clone();
    tokio::task::spawn_blocking(move || -> Result<(), EngineError> {
        let base = paths_check.final_path.base_dir();
        let current_base = std::fs::canonicalize(base)
            .map_err(|e| EngineError::from_io_with_path(base.display().to_string(), e))?;
        if current_base != base || !current_base.is_dir() {
            return Err(EngineError::UnsafePath(format!(
                "download base '{}' changed while waiting for the transfer lock",
                base.display()
            )));
        }
        paths_check.final_path.reverify()?;
        paths_check.part_path.reverify()?;
        if !overwrite && paths_check.final_path.as_path().exists() {
            return Err(EngineError::InvalidInput(format!(
                "destination '{}' already exists and overwrite is disabled",
                paths_check.final_path.as_path().display()
            )));
        }
        Ok(())
    })
    .await
    .map_err(|e| EngineError::Io(format!("verify download paths task panicked: {e}")))?
}

/// Stateless transfer execution kernel coordinating chunk planning, DC lanes,
/// adaptive concurrency, error recovery, disk I/O, and SQLite persistence.
#[derive(Debug, Clone)]
pub struct TransferKernel {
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
    pub fn new(config: EngineConfig, storage: StorageHandle, pool: Arc<DcPoolCoordinator>) -> Self {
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

    /// Executes a chunked download (known-size parallel or unknown-size streaming) with
    /// crash-consistent `.part` staging, `ChunkBitmap` persistence, atomic rename, and
    /// optional `--rewrite-ext` before persisting `Completed` and `transfer_history`.
    pub(crate) async fn execute_download(
        &self,
        req: KernelDownloadRequest,
        task_id: TransferId,
        paths: StagingPaths,
        rewrite_engine: Option<(&EngineHandle, &BatchDestinations)>,
        ctrl: Arc<TaskControl>,
        claim_tracker: Arc<ClaimTracker>,
    ) -> Result<KernelDownloadResult, EngineError> {
        let cancel = &ctrl.cancel;
        let _destination_lock =
            crate::disk::acquire_destination_lock(paths.final_path.as_path(), cancel).await?;
        verify_download_paths(&paths, req.overwrite).await?;

        let known_total = req.media.size;
        let (_slot, mut task, ()) = self
            .acquire_slot_and_claim(
                ClaimRequest {
                    initial_id: task_id,
                    kind: TransferKind::Download,
                    namespace: &req.namespace,
                    restart: req.restart,
                    known_total,
                    destination: Some(paths.final_path.as_path().to_path_buf()),
                    pause_on_cancel: req.pause_on_cancel,
                },
                &ctrl,
                &claim_tracker,
                || async {
                    let mut spec = self
                        .prepare_download_claim(&req, task_id, &paths, now_unix_ms())
                        .await?;
                    // Persist the --rewrite-ext decision with the claim so a later resume
                    // re-applies it; a retry without rewrite clears the flag in the same
                    // transaction (skipped entirely for a brand-new non-rewrite task).
                    if rewrite_engine.is_some()
                        || !matches!(spec.precondition, TaskClaimPrecondition::Absent)
                    {
                        spec.metadata_update = Some((
                            format!("download_rewrite:{task_id}"),
                            rewrite_engine.is_some().then(|| "true".to_string()),
                        ));
                    }
                    Ok((spec, ()))
                },
            )
            .await?;
        let task_id = task.id;

        let outcome = match known_total {
            Some(total_size) => {
                match self
                    .run_known_size_download(&req, &mut task, &paths, total_size, cancel)
                    .await
                {
                    Ok(download_known::KnownDownloadOutcome::Staged(staged)) => Ok(staged),
                    Ok(download_known::KnownDownloadOutcome::SwitchToStream {
                        location,
                        refreshes_used,
                    }) => {
                        let mut stream_req = req.clone();
                        stream_req.media.location = location;
                        stream_req.media.size = None;
                        self.run_unknown_size_download(
                            &stream_req,
                            &mut task,
                            &paths,
                            refreshes_used,
                            cancel,
                        )
                        .await
                    }
                    Err(err) => Err(err),
                }
            }
            None => {
                self.run_unknown_size_download(&req, &mut task, &paths, 0, cancel)
                    .await
            }
        };

        let outcome = match outcome {
            Ok(staged) => {
                // Deliver the complete staging counts even when publication fails below;
                // only a successful publication may transition the task to Completed.
                let mut pre_complete = staged.final_progress.clone();
                pre_complete.state = TransferState::Running;
                self.pool.bus().emit_progress(pre_complete, true);
                self.publish_download(staged, rewrite_engine, &paths, req.overwrite, &mut task)
                    .await
            }
            Err(err) => Err(err),
        };

        match outcome {
            Ok(finalized) => {
                if finalized.result.destination != paths.final_path.as_path() {
                    self.pool.bus().emit(EngineEvent::TaskDestinationChanged {
                        task_id,
                        namespace: task.namespace.clone(),
                        destination: Some(finalized.result.destination.clone()),
                    });
                }
                if let Err(err) = self
                    .persist_transition(
                        task_id,
                        TransferState::Running,
                        &[],
                        TransferState::Completed,
                        None,
                        None,
                    )
                    .await
                {
                    return Err(self
                        .fail_task_and_emit(&mut task, err, &claim_tracker)
                        .await);
                }
                claim_tracker.mark_settled(TransferState::Completed);
                self.pool
                    .bus()
                    .emit_progress(finalized.final_progress, true);
                Ok(finalized.result)
            }
            Err(EngineError::Canceled) => {
                self.handle_transfer_cancel(
                    &mut task,
                    ctrl.effective_pause_on_cancel(req.pause_on_cancel),
                    &claim_tracker,
                )
                .await
            }
            Err(err) => Err(self
                .fail_task_and_emit(&mut task, err, &claim_tracker)
                .await),
        }
    }

    /// Publishes a completed `.part` file: plans `--rewrite-ext` against the staged bytes and
    /// renames straight to the rewritten name while its reservation stays held, so a rewrite
    /// failure never publishes or discards an unrevised destination.
    async fn publish_download(
        &self,
        staged: StagedDownload,
        engine: Option<(&EngineHandle, &BatchDestinations)>,
        paths: &StagingPaths,
        overwrite: bool,
        task: &mut TransferTask,
    ) -> Result<FinalizedDownload, EngineError> {
        // Sniff the complete .part, never publish a temporary file at the unrewritten name.
        let target = if let Some((engine, batch)) = engine {
            let batch = Arc::clone(batch);
            let paths = paths.clone();
            let engine = engine.clone();
            let planned = tokio::task::spawn_blocking(move || {
                let target =
                    crate::services::dl::rewrite::prepare_rewrite(&engine, &paths, overwrite)?;
                let path = target
                    .as_ref()
                    .map_or(paths.final_path.as_path(), |t| t.0.as_path());
                crate::services::dl::check_unique_destination(
                    &mut batch.lock().unwrap_or_else(|p| p.into_inner()),
                    path,
                )?;
                Ok::<_, EngineError>(target)
            })
            .await
            .map_err(|e| EngineError::Io(format!("rewrite-ext task panicked: {e}")))
            .and_then(|r| r);
            match planned {
                Ok(target) => target,
                Err(err) => {
                    staged.writer.close().await;
                    return Err(err);
                }
            }
        } else {
            None
        };
        // Hold the reservation and OS lock until the disk writer publishes the new name.
        let dest = if let Some(target) = target {
            let dest = target.0.as_path().to_owned();
            task.updated_at_ms = now_unix_ms();
            if let Err(err) = self
                .storage
                .update_task_destination(task.id, Some(&dest), false, task.updated_at_ms)
                .await
            {
                staged.writer.close().await;
                return Err(err.into());
            }
            task.destination = Some(dest);
            staged
                .writer
                .finalize_to(overwrite, staged.mtime, Some(Box::new(target)))
                .await?
        } else {
            staged.writer.finalize(overwrite, staged.mtime).await?
        };
        Ok(FinalizedDownload {
            result: KernelDownloadResult {
                task_id: task.id,
                destination: dest,
                total_bytes: staged.final_progress.total_bytes,
                resumed_bytes: staged.resumed_bytes,
                mtime: staged.mtime,
            },
            final_progress: staged.final_progress,
        })
    }

    pub(crate) async fn legacy_partial_matches(
        &self,
        id: TransferId,
        path: &Path,
    ) -> Result<bool, EngineError> {
        // A shared, user-visible name and a matching length cannot establish
        // ownership. Reconciliation also clears the CRC on a mismatch.
        let Some((bitmap, Some(crc))) = self.storage.get_bitmap_with_crc(id).await? else {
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

    async fn prepare_download_claim(
        &self,
        req: &KernelDownloadRequest,
        id: TransferId,
        paths: &StagingPaths,
        now_ms: i64,
    ) -> Result<TaskClaimSpec, EngineError> {
        let known_size = req.media.size.unwrap_or(0);
        let existing = self.storage.get_task(id).await?;
        validate_existing_for_start(
            existing.as_ref(),
            TransferKind::Download,
            &req.namespace,
            req.restart,
        )?;
        // The path was reserved before waiting for a task slot. A file
        // outside our private naming scheme may have changed in the meantime.
        let part = paths.part_path.as_path();
        let legacy = !crate::disk::is_private_staging(id, part);
        if legacy
            && (existing.as_ref().is_none_or(|task| {
                task.state.is_terminal() || task.staging_path.as_deref() != Some(part)
            }) || !self.legacy_partial_matches(id, part).await?)
        {
            return Err(EngineError::UnsafePath(format!(
                "legacy staging file '{}' changed while queued",
                part.display()
            )));
        }
        if !req.restart
            && let Some(mut existing) = existing
        {
            let precondition = TaskClaimPrecondition::Matches {
                state: existing.state,
                attempt: existing.attempt,
                updated_at_ms: existing.updated_at_ms,
            };
            let (stored_bm, stored_crc) = self
                .storage
                .get_bitmap_with_crc(id)
                .await?
                .unwrap_or_else(|| (existing.bitmap.clone(), None));

            let same_payload = existing.media.as_ref().is_some_and(|media| {
                resume::same_download_payload(&media.location, &req.media.location)
            });
            let same_staging = existing.staging_path.as_deref() == Some(paths.part_path.as_path());

            existing.media = Some(req.media.clone());
            existing.destination = Some(paths.final_path.as_path().to_path_buf());
            existing.staging_path = Some(paths.part_path.as_path().to_path_buf());
            existing.updated_at_ms = now_ms;

            let resume_valid = if known_size == 0
                || !same_payload
                || !same_staging
                || stored_bm.total_size() != known_size
            {
                false
            } else if legacy {
                true
            } else {
                let part_path = paths.part_path.as_path().to_path_buf();
                let bm_check = stored_bm.clone();
                tokio::task::spawn_blocking(move || {
                    tdl_storage::try_validate_part_for_resume(&part_path, &bm_check, stored_crc)
                        .map_err(|e| {
                            if e.kind() == std::io::ErrorKind::InvalidInput {
                                EngineError::UnsafePath(part_path.display().to_string())
                            } else {
                                EngineError::from_io_with_path(part_path.display().to_string(), e)
                            }
                        })
                })
                .await
                .map_err(|e| EngineError::Io(format!("validate part task panicked: {e}")))??
            };

            let part_header_crc32 = if resume_valid {
                existing.bitmap = self
                    .storage
                    .verify_download_chunks(id, paths.part_path.as_path().to_owned(), stored_bm)
                    .await?;
                stored_crc
            } else {
                existing.bitmap = ChunkBitmap::new(known_size);
                None
            };
            return Ok(TaskClaimSpec {
                task: existing,
                restart: false,
                precondition,
                part_header_crc32,
                metadata_update: None,
                now_ms,
            });
        }

        let mut task = TransferTask::new(
            req.namespace.clone(),
            TransferKind::Download,
            known_size,
            now_ms,
        );
        task.id = id;
        task.media = Some(req.media.clone());
        task.destination = Some(paths.final_path.as_path().to_path_buf());
        task.staging_path = Some(paths.part_path.as_path().to_path_buf());
        Ok(TaskClaimSpec {
            task,
            restart: req.restart,
            precondition: if req.restart {
                TaskClaimPrecondition::Any
            } else {
                TaskClaimPrecondition::Absent
            },
            part_header_crc32: None,
            metadata_update: None,
            now_ms,
        })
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
