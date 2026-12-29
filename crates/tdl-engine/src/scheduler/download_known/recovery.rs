use std::sync::atomic::Ordering;

use tdl_core::{ChunkBitmap, MediaDescriptor, TransferKind, TransferState};
use tdl_storage::TaskStateUpdateOutcome;

use super::{ChunkRequest, DownloadSharedState};
use crate::CancelToken;
use crate::disk::BoundedDiskWriter;
use crate::error::EngineError;
use crate::events::TaskProgressSnapshot;
use crate::events::{EngineEvent, NoticeLevel};
use crate::scheduler::download_common::refresh_file_reference_with_flood_retry;
use crate::scheduler::retry::FloodHandler;
use crate::scheduler::{TransferKernel, select_matching_media};

impl TransferKernel {
    pub(super) async fn refresh_file_ref_single_flight(
        &self,
        shared: &DownloadSharedState,
        writer: &BoundedDiskWriter,
        observed_epoch: u64,
        epoch_cancel: &CancelToken,
        outer_cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let Some(_guard) = shared
            .endpoint
            .lock_refresh(observed_epoch, epoch_cancel)
            .await?
        else {
            return Ok(());
        };
        if epoch_cancel.is_cancelled() {
            return Ok(());
        }
        let count = shared.refresh_count.fetch_add(1, Ordering::AcqRel) + 1;
        if count > self.config.max_file_ref_refreshes {
            return Err(EngineError::Protocol(format!(
                "file reference expired more than {} times",
                self.config.max_file_ref_refreshes
            )));
        }

        let max_flood_retries = self.config.max_flood_retries();
        let mut flood_handler = FloodHandler::Shared {
            kernel: self,
            task_id: shared.task_id,
            state: &shared.task_state,
        };
        let refreshed = refresh_file_reference_with_flood_retry(
            &self.pool,
            &shared.media.origin,
            max_flood_retries,
            &mut flood_handler,
            outer_cancel,
        )
        .await?;
        let current_loc = shared.endpoint.location().await;
        let chosen = select_matching_media(&refreshed, &current_loc).ok_or_else(|| {
            EngineError::NotFound("refreshed origin returned no matching media".into())
        })?;

        let old_total = shared.total_size.load(Ordering::Acquire);
        let payload_changed = current_loc.payload_id() != chosen.location.payload_id();
        if payload_changed && chosen.size.is_none() {
            self.reset_download_epoch(shared, writer, chosen.location, None, outer_cancel)
                .await?;
            self.pool.bus().emit(EngineEvent::LogNotice {
                level: NoticeLevel::Info,
                task_id: Some(shared.task_id),
                message: "refreshed expired file reference; switching to streaming download"
                    .to_string(),
            });
            return Ok(());
        }
        let new_total = chosen.size.unwrap_or(old_total);
        if new_total != old_total || payload_changed {
            self.reset_download_epoch(
                shared,
                writer,
                chosen.location,
                Some(new_total),
                outer_cancel,
            )
            .await?;
        } else {
            let _bm = shared.bitmap.lock().await;
            shared
                .endpoint
                .apply_refreshed_location(chosen.location)
                .await;
            self.persist_download_media(shared).await?;
        }

        self.pool.bus().emit(EngineEvent::LogNotice {
            level: NoticeLevel::Info,
            task_id: Some(shared.task_id),
            message: "refreshed expired file reference".to_string(),
        });
        Ok(())
    }

    /// Commits a payload/size epoch reset under `size_epoch_lock -> bitmap -> queue`.
    /// `new_size = None` switches the task into unknown-size streaming mode.
    async fn reset_download_epoch(
        &self,
        shared: &DownloadSharedState,
        writer: &BoundedDiskWriter,
        new_location: tdl_protocol::FileLocation,
        new_size: Option<u64>,
        outer_cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let _size_write = shared.size_epoch_lock.write().await;
        let mut bm_guard = shared.bitmap.lock().await;
        let mut queue = shared.queue.lock().await;
        let total = new_size.unwrap_or(0);
        let new_bm = ChunkBitmap::new(total);
        let replan = new_bm.missing_aligned_chunks(shared.part_size, shared.align)?;
        // Advance `reset_epoch` before publishing the replacement location so any sibling
        // reading the new endpoint (or failing on the old one during SQLite awaits) observes
        // the epoch transition.
        queue.pending.clear();
        shared.reset_epoch.fetch_add(1, Ordering::AcqRel);
        let media = MediaDescriptor {
            size: new_size,
            location: new_location.clone(),
            ..shared.media.clone()
        };
        // A failed commit must leave the old file intact. Once committed, no old
        // ranges can be reused, even if resizing fails or the process exits.
        self.storage
            .replace_download_payload(shared.task_id, media, tdl_core::now_unix_ms())
            .await?;
        if new_size.is_some() {
            writer.reset_total_size(total).await?;
        }
        shared
            .endpoint
            .apply_refreshed_location(new_location.clone())
            .await;
        shared.total_size.store(total, Ordering::Release);
        shared.progress.resumed_bytes.store(0, Ordering::Release);
        shared.mtime.store(0, Ordering::Release);
        *bm_guard = new_bm;
        shared.progress.chunks_done.store(0, Ordering::Release);
        shared.header_flushed.store(false, Ordering::Release);
        if new_size.is_none() {
            *shared.switch_to_stream.lock().await = Some(new_location);
        }
        queue
            .pending
            .extend(replan.into_iter().map(ChunkRequest::from));
        shared
            .progress
            .total_chunks
            .store(queue.pending.len() as u64, Ordering::Release);
        queue.cancel.cancel();
        queue.cancel = outer_cancel.child_token();
        if new_size.is_some() {
            // Reconcile while the queue is locked so replacement-epoch workers cannot
            // spawn and enter `WaitingRateLimit` before superseded rate-limit state is cleared.
            self.reconcile_shared_rate_limit(shared, outer_cancel)
                .await?;
        }
        // Publish the reset under the same locks so subscribers observe the
        // replacement epoch's zeroed counters before any new commits.
        let dc_id = shared.endpoint.effective_dc().await;
        let state = shared.task_state.lock().await;
        self.pool.bus().emit_payload_reset(
            self.download_progress(shared, 0, dc_id, *state),
            Some(&shared.attempt_cancel),
        );
        Ok(())
    }

    /// Reconciles a task left in `WaitingRateLimit` by canceled obsolete epoch workers back to
    /// `Running` so the replacement epoch reports accurate state immediately.
    async fn reconcile_shared_rate_limit(
        &self,
        shared: &DownloadSharedState,
        outer_cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let mut state_guard = shared.task_state.lock().await;
        if outer_cancel.is_cancelled() {
            return Ok(());
        }
        let outcome = self
            .persist_transition_if(
                shared.task_id,
                TransferState::WaitingRateLimit,
                TransferState::Running,
                None,
                Some(&shared.attempt_cancel),
            )
            .await?;
        *state_guard = match outcome {
            TaskStateUpdateOutcome::Updated(updated) => updated.state,
            TaskStateUpdateOutcome::StateMismatch(actual) => actual,
        };
        Ok(())
    }

    /// Stores the live location and size of the media in the task row. Leaves the state alone:
    /// flood-wait transitions own it and may run at the same time. Callers hold `shared.bitmap`
    /// so concurrent persists land in order.
    pub(super) async fn persist_download_media(
        &self,
        shared: &DownloadSharedState,
    ) -> Result<(), EngineError> {
        let total_size = shared.total_size.load(Ordering::Acquire);
        let media = MediaDescriptor {
            size: Some(total_size),
            location: shared.endpoint.location().await,
            ..shared.media.clone()
        };
        self.storage
            .update_task_media(
                shared.task_id,
                &media,
                total_size,
                None,
                tdl_core::now_unix_ms(),
            )
            .await?;
        Ok(())
    }

    pub(super) async fn emit_progress_snapshot(
        &self,
        shared: &DownloadSharedState,
        bytes_done: u64,
        force: bool,
    ) {
        let dc_id = shared.endpoint.effective_dc().await;
        let state = shared.task_state.lock().await;
        let snapshot = self.download_progress(shared, bytes_done, dc_id, *state);
        if force {
            self.pool.bus().emit_progress(snapshot, true);
        } else {
            self.pool
                .bus()
                .emit_worker_progress(snapshot, &shared.attempt_cancel);
        }
    }

    pub(super) fn download_progress(
        &self,
        shared: &DownloadSharedState,
        bytes_done: u64,
        dc_id: i32,
        state: TransferState,
    ) -> TaskProgressSnapshot {
        let total_bytes = shared.total_size.load(Ordering::Acquire);
        let (bytes_per_sec, eta_seconds) = crate::scheduler::rate_and_eta(
            bytes_done,
            shared.progress.resumed_bytes.load(Ordering::Acquire),
            total_bytes,
            shared.progress.started_at.elapsed().as_secs_f64(),
        );
        TaskProgressSnapshot {
            task_id: shared.task_id,
            namespace: shared.namespace.clone(),
            kind: TransferKind::Download,
            state,
            bytes_done,
            total_bytes,
            chunks_done: shared.progress.chunks_done.load(Ordering::Acquire),
            total_chunks: shared.progress.total_chunks.load(Ordering::Acquire),
            bytes_per_sec,
            eta_seconds,
            active_workers: shared.progress.active_workers.load(Ordering::Acquire) as usize,
            target_workers: self
                .pool
                .adaptive()
                .target_workers(dc_id, self.config.app.threads),
            updated_at_ms: tdl_core::now_unix_ms(),
        }
    }
}
