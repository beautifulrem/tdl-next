use super::download_known::KnownDownloadOutcome;
use super::{
    ClaimRequest, FinalizedDownload, KernelDownloadRequest, KernelDownloadResult, StagedDownload,
    TransferKernel, claim_precondition,
};
use crate::disk::{PublicationError, StagingPaths};
use crate::engine::{ClaimTracker, EngineHandle, TaskControl};
use crate::error::EngineError;
use crate::events::EngineEvent;
use crate::services::dl::{BatchDestinations, matches_publication};
use std::path::Path;
use std::sync::Arc;
use tdl_core::{ChunkBitmap, TransferId, TransferKind, TransferState, TransferTask};
use tdl_storage::{DownloadPublication, TaskClaimPrecondition, TaskClaimSpec};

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
        paths_check.reverify()?;
        let path = paths_check.final_path.as_path();
        if let Some(reviewed) = &paths_check.reviewed {
            reviewed.verify_path(path)?;
            // Reject an unusable directory before claiming a protected task
            // or changing an existing partial. Verification retries sync the
            // published name themselves and temporary clones need no flush.
            if !paths_check.temporary && reviewed.verify_task_id.is_none() {
                tdl_storage::sync_publication(path).map_err(|err| {
                    EngineError::from_io_with_path(path.display().to_string(), err)
                })?;
            }
            return Ok(());
        }
        if !overwrite && path.exists() {
            return Err(paths_check.overwrite_disabled());
        }
        Ok(())
    })
    .await
    .map_err(|e| EngineError::Io(format!("verify download paths task panicked: {e}")))?
}

// A visible rename alone cannot establish durability. Keep the retry ID
// and checksums for both interruptions and storage failures.
fn publication_status(
    path: &Path,
    sync: Option<Result<(), PublicationError>>,
) -> (TransferState, Option<EngineError>) {
    match sync {
        Some(Ok(())) => (TransferState::Completed, None),
        None => (TransferState::Paused, Some(EngineError::Canceled)),
        Some(Err(PublicationError::Verification(err))) => (TransferState::Failed, Some(err)),
        Some(Err(PublicationError::Directory(err)))
            if tdl_storage::directory_sync_unavailable(&err) =>
        {
            (TransferState::Paused, Some(err.into()))
        }
        Some(Err(PublicationError::Directory(err))) => (
            TransferState::Failed,
            Some(EngineError::from_io_with_path(
                path.display().to_string(),
                err,
            )),
        ),
    }
}

#[test]
fn publication_distinguishes_disk_errors_from_unavailable_directory_sync() {
    use std::io::ErrorKind;

    let status = |kind: ErrorKind| {
        publication_status(
            Path::new("file.bin"),
            Some(Err(std::io::Error::from(kind).into())),
        )
    };
    assert_eq!(status(ErrorKind::PermissionDenied).0, TransferState::Paused);
    assert_eq!(status(ErrorKind::Unsupported).0, TransferState::Paused);
    assert_eq!(status(ErrorKind::Other).0, TransferState::Failed);
    let changed = EngineError::execution_change(serde_json::json!({"field":"destination_state"}));
    assert_eq!(
        publication_status(Path::new("file.bin"), Some(Err(changed.clone().into()))),
        (TransferState::Failed, Some(changed))
    );
    assert!(matches!(
        status(ErrorKind::StorageFull),
        (TransferState::Failed, Some(EngineError::DiskFull { path, .. })) if path == "file.bin"
    ));
}

impl TransferKernel {
    // A rename may have succeeded before the sync or completion write failed.
    // Only reconcile the original file, under the same lock as publication.
    pub(crate) async fn retry_publication(
        &self,
        task: TransferTask,
        req: &KernelDownloadRequest,
        paths: &StagingPaths,
        rewrite: Option<&BatchDestinations>,
        cancel: &crate::CancelToken,
    ) -> Result<Option<KernelDownloadResult>, EngineError> {
        let id = task.id;
        let planned = paths.final_path.as_path();
        if req.restart
            || paths.temporary
            || task.namespace != req.namespace
            || !matches_publication(&task, &req.media, planned, rewrite.is_some())
        {
            return Ok(None);
        }
        let Some(destination) = task.destination.clone() else {
            return Ok(None);
        };
        let _lock = crate::disk::acquire_destination_lock(&destination, cancel).await?;
        if let Some(reviewed) = &paths.reviewed {
            // The previous attempt may already have published a sniffed
            // extension while the name in the saved plan is still vacant.
            if reviewed.verify_task_id.is_none() {
                reviewed.allow_overwrite(&destination)?;
                return Ok(None);
            }
            if reviewed.verify_task_id != Some(id)
                || destination != planned
                || !self.storage.checked_download(id).await?
            {
                return Ok(None);
            }
        } else {
            // A checked download cannot be adopted by an ordinary retry.
            let was_rewritten = self.resume_rewrite(id).await?;
            if destination != planned && !was_rewritten {
                return Ok(None);
            }
        }
        verify_download_paths(paths, true).await?;
        let total_bytes = task.bitmap.total_size();
        let from = task.state;
        // Claim the name before the storage transaction can mark this task
        // completed. A failed check must leave it available for publication.
        let destinations = || rewrite.map(|batch| batch.lock().unwrap_or_else(|p| p.into_inner()));
        if let Some(mut seen) = destinations() {
            crate::services::dl::check_unique_destination(&mut seen, &destination)?;
        }
        let now = tdl_core::now_unix_ms();
        let file_only_sync = match self
            .storage
            .finish_published_download(task, now, cancel, true)
            .await
        {
            Ok(DownloadPublication::Complete) => false,
            Ok(DownloadPublication::FileOnly) => true,
            other => {
                if let Some(mut seen) = destinations() {
                    seen.remove(&crate::disk::dest_collision_key(&destination).into_path());
                }
                other?;
                return Ok(None);
            }
        };
        // Recovery never claims a new attempt. A fresh subscriber still needs
        // the task and its size before it can apply the terminal state.
        self.pool.bus().emit(EngineEvent::TaskAdded {
            task_id: id,
            namespace: req.namespace.clone(),
            kind: TransferKind::Download,
            total_bytes,
            destination: Some(destination.clone()),
        });
        self.emit_state_changed(id, from, TransferState::Completed, None, now);
        Ok(Some(KernelDownloadResult {
            task_id: id,
            destination,
            total_bytes,
            resumed_bytes: total_bytes,
            mtime: None,
            sync_error: None,
            file_only_sync,
        }))
    }

    pub(crate) async fn resume_rewrite(&self, id: TransferId) -> Result<bool, EngineError> {
        match self
            .storage
            .get_app_metadata(&TaskClaimSpec::download_policy_key(id))
            .await?
            .as_deref()
        {
            Some(TaskClaimSpec::CHECKED_DOWNLOAD) => Err(EngineError::InvalidInput(
                "Resume with tdln dl --expect-plan FILE or start over with --restart".into(),
            )),
            policy => Ok(policy == Some("true")),
        }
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
                        .prepare_download_claim(&req, task_id, &paths, tdl_core::now_unix_ms())
                        .await?;
                    let policy = if paths.reviewed.is_some() {
                        Some(TaskClaimSpec::CHECKED_DOWNLOAD)
                    } else {
                        rewrite_engine.is_some().then_some("true")
                    };
                    if policy.is_some()
                        || !matches!(spec.precondition, TaskClaimPrecondition::Absent)
                    {
                        spec.metadata_update = Some((
                            TaskClaimSpec::download_policy_key(task_id),
                            policy.map(str::to_owned),
                        ));
                    }
                    Ok((spec, ()))
                },
            )
            .await?;
        let task_id = task.id;

        let outcome = self
            .stage_and_publish(&req, &mut task, &paths, rewrite_engine, cancel)
            .await;

        match outcome {
            Ok(finalized) => {
                if finalized.result.destination != paths.final_path.as_path() {
                    self.pool.bus().emit(EngineEvent::TaskDestinationChanged {
                        task_id,
                        namespace: task.namespace.clone(),
                        destination: Some(finalized.result.destination.clone()),
                    });
                }
                let mut published = finalized.result;
                let ordinary_download = paths.reviewed.is_none() && !paths.temporary;
                let mut progress = finalized.final_progress;
                let state = progress.state;
                let reason = published.sync_error.as_deref().map(ToString::to_string);
                let source = match self
                    .persist_transition(task_id, TransferState::Running, state, reason, None)
                    .await
                {
                    Ok(saved) => {
                        claim_tracker.mark_settled(state);
                        // A denied or unsupported directory flush can be recovered
                        // immediately. Keep the paused row until verification and
                        // the completion transaction both succeed.
                        if ordinary_download
                            && state == TransferState::Paused
                            && !cancel.is_cancelled()
                        {
                            let now = tdl_core::now_unix_ms();
                            match self
                                .storage
                                .finish_published_download(saved, now, cancel, false)
                                .await
                            {
                                Ok(DownloadPublication::Unfinished) => {}
                                Ok(done) => {
                                    published.file_only_sync =
                                        matches!(done, DownloadPublication::FileOnly);
                                    published.sync_error = None;
                                    progress.state = TransferState::Completed;
                                    claim_tracker.mark_settled(progress.state);
                                    self.emit_state_changed(
                                        task_id,
                                        state,
                                        progress.state,
                                        None,
                                        now,
                                    );
                                }
                                Err(err) => published.sync_error = Some(Box::new(err.into())),
                            }
                        }
                        self.pool.bus().emit_progress(progress, true);
                        match &published.sync_error {
                            Some(err) => err.clone(),
                            None => return Ok(published),
                        }
                    }
                    Err(err) => {
                        // Preserve the sync failure if writing the state also fails.
                        let err = match &published.sync_error {
                            Some(sync) => EngineError::Storage(format!(
                                "sync pending for published download {task_id} ({sync}), could not record {state} state ({err})"
                            )),
                            None => err,
                        };
                        let err = self
                            .fail_task_and_emit(&mut task, err, &claim_tracker)
                            .await;
                        if ordinary_download && published.sync_error.is_none() {
                            return Err(err);
                        }
                        Box::new(err)
                    }
                };
                Err(EngineError::PartialDownload {
                    source,
                    summary: Box::new(crate::DownloadSummary {
                        completed: vec![published],
                        ..Default::default()
                    }),
                })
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

    async fn stage_and_publish(
        &self,
        req: &KernelDownloadRequest,
        task: &mut TransferTask,
        paths: &StagingPaths,
        rewrite_engine: Option<(&EngineHandle, &BatchDestinations)>,
        cancel: &crate::CancelToken,
    ) -> Result<FinalizedDownload, EngineError> {
        let staged = match req.media.size {
            Some(total) => match self
                .run_known_size_download(req, task, paths, total, cancel)
                .await?
            {
                KnownDownloadOutcome::Staged(staged) => staged,
                KnownDownloadOutcome::SwitchToStream {
                    location,
                    refreshes_used,
                } => {
                    let mut stream_req = req.clone();
                    stream_req.media.location = location;
                    stream_req.media.size = None;
                    self.run_unknown_size_download(&stream_req, task, paths, refreshes_used, cancel)
                        .await?
                }
            },
            None => {
                self.run_unknown_size_download(req, task, paths, 0, cancel)
                    .await?
            }
        };
        // Publication can still fail after all bytes have reached staging.
        let mut pre_complete = staged.final_progress.clone();
        pre_complete.state = TransferState::Running;
        self.pool.bus().emit_progress(pre_complete, true);
        self.publish_download(staged, rewrite_engine, paths, req.overwrite, task, cancel)
            .await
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
        cancel: &crate::CancelToken,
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
        if let Some(target) = &target {
            let dest = target.0.as_path().to_owned();
            task.updated_at_ms = tdl_core::now_unix_ms();
            if let Err(err) = self
                .storage
                .update_task_destination(task.id, Some(&dest), false, task.updated_at_ms)
                .await
            {
                staged.writer.close().await;
                return Err(err.into());
            }
            task.destination = Some(dest);
        }
        let (dest, sync) = staged
            .writer
            .finalize_to(
                overwrite,
                staged.mtime,
                target.map(Box::new),
                Some(cancel.clone()),
            )
            .await?;
        let mut final_progress = staged.final_progress;
        let (state, sync_error) = publication_status(&dest, sync);
        final_progress.state = state;
        Ok(FinalizedDownload {
            result: KernelDownloadResult {
                task_id: task.id,
                destination: dest,
                total_bytes: final_progress.total_bytes,
                resumed_bytes: staged.resumed_bytes,
                mtime: staged.mtime,
                sync_error: sync_error.map(Box::new),
                file_only_sync: false,
            },
            final_progress,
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
        let precondition = claim_precondition(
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
        let (mut task, part_header_crc32) =
            if let Some(mut task) = existing.filter(|_| !req.restart) {
                let crc = self
                    .resume_download_progress(&mut task, req, paths, legacy)
                    .await?;
                (task, crc)
            } else {
                let mut task = TransferTask::new(
                    req.namespace.clone(),
                    TransferKind::Download,
                    known_size,
                    now_ms,
                );
                task.id = id;
                (task, None)
            };
        task.media = Some(req.media.clone());
        task.destination = Some(paths.final_path.as_path().to_path_buf());
        task.staging_path = Some(part.to_owned());
        task.updated_at_ms = now_ms;
        Ok(TaskClaimSpec {
            task,
            restart: req.restart,
            precondition,
            part_header_crc32,
            metadata_update: None,
            now_ms,
        })
    }

    async fn resume_download_progress(
        &self,
        existing: &mut TransferTask,
        req: &KernelDownloadRequest,
        paths: &StagingPaths,
        legacy: bool,
    ) -> Result<Option<u32>, EngineError> {
        let id = existing.id;
        // Check under the destination lock before reusing a partial, including
        // CLI retries that did not go through the TUI resume entrypoint.
        if paths.reviewed.is_none() {
            self.resume_rewrite(id).await?;
        }
        let part = paths.part_path.as_path();
        let known_size = req.media.size.unwrap_or(0);
        let (stored_bm, stored_crc) = self
            .storage
            .get_bitmap_with_crc(id)
            .await?
            .unwrap_or_else(|| (existing.bitmap.clone(), None));

        let same_payload = existing
            .media
            .as_ref()
            .is_some_and(|media| media.location.payload_id() == req.media.location.payload_id());
        let same_staging = existing.staging_path.as_deref() == Some(part);
        let resume_valid = if known_size == 0
            || !same_payload
            || !same_staging
            || stored_bm.total_size() != known_size
        {
            false
        } else if legacy {
            true
        } else {
            let part_path = part.to_owned();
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

        if resume_valid {
            existing.bitmap = self
                .storage
                .verify_download_chunks(id, part.to_owned(), stored_bm)
                .await?;
            Ok(stored_crc)
        } else {
            existing.bitmap = ChunkBitmap::new(known_size);
            Ok(None)
        }
    }
}
