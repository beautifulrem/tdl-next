use std::sync::atomic::Ordering;

use tdl_core::{ChunkBitmap, MediaDescriptor, TransferKind, TransferState};
use tdl_storage::TaskStateUpdateOutcome;

use super::{DownloadSharedState, QueuedChunk};
use crate::CancelToken;
use crate::disk::BoundedDiskWriter;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};
use crate::scheduler::download_common::{
    FloodHandler, FloodStateTarget, ProgressParams, refresh_file_reference_with_flood_retry,
};
use crate::scheduler::resume::same_download_payload;
use crate::scheduler::{TransferKernel, now_unix_ms, select_matching_media};

impl TransferKernel {
    pub(super) async fn refresh_file_ref_single_flight(
        &self,
        shared: &DownloadSharedState,
        writer: &BoundedDiskWriter,
        observed_epoch: u64,
        epoch_cancel: &CancelToken,
        outer_cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let _guard = shared.endpoint.lock_refresh(epoch_cancel).await?;
        if shared.endpoint.refresh_epoch.load(Ordering::Acquire) != observed_epoch
            || epoch_cancel.is_cancelled()
        {
            return Ok(());
        }
        let count = shared.refresh_count.fetch_add(1, Ordering::AcqRel) + 1;
        if count > shared.max_file_ref_refreshes {
            return Err(EngineError::Protocol(format!(
                "file reference expired more than {} times",
                shared.max_file_ref_refreshes
            )));
        }

        let max_flood_retries = shared.max_chunk_retries.max(3);
        let mut flood_handler = FloodHandler::Kernel {
            kernel: self,
            task_id: shared.task_id,
            target: FloodStateTarget::Shared(&shared.task_state),
        };
        let refreshed = refresh_file_reference_with_flood_retry(
            &self.pool,
            &shared.media.origin,
            max_flood_retries,
            &mut flood_handler,
            outer_cancel,
        )
        .await?;
        let current_loc = shared.endpoint.location.read().await.clone();
        let chosen = select_matching_media(&refreshed, &current_loc).ok_or_else(|| {
            EngineError::NotFound("refreshed origin returned no matching media".into())
        })?;

        let old_total = shared.total_size.load(Ordering::Acquire);
        let payload_changed = !same_download_payload(&current_loc, &chosen.location);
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
        let mut q_guard = shared.queue.lock().await;
        let total = new_size.unwrap_or(0);
        let new_bm = ChunkBitmap::new(total);
        let replan = if new_size.is_some() {
            let plan = new_bm.missing_aligned_chunks(shared.part_size, shared.align)?;
            writer.reset_total_size(total).await?;
            plan
        } else {
            Vec::new()
        };
        // Advance `reset_epoch` before publishing the replacement location so any sibling
        // reading the new endpoint (or failing on the old one during SQLite awaits) observes
        // the epoch transition.
        let new_epoch = shared.reset_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        shared
            .endpoint
            .apply_refreshed_location(new_location.clone())
            .await;
        shared.total_size.store(total, Ordering::Release);
        shared.progress.resumed_bytes.store(0, Ordering::Release);
        shared.mtime.store(0, Ordering::Release);
        let now_ms = now_unix_ms();
        self.storage
            .reset_bitmap(shared.task_id, total, now_ms)
            .await?;
        let media = MediaDescriptor {
            size: new_size,
            location: new_location.clone(),
            ..shared.media.clone()
        };
        self.storage
            .update_task_media(shared.task_id, &media, total, None, now_ms)
            .await?;
        *bm_guard = new_bm;
        q_guard.clear();
        shared.progress.chunks_done.store(0, Ordering::Release);
        shared.header_flushed.store(false, Ordering::Release);
        if new_size.is_none() {
            *shared.switch_to_stream.lock().await = Some(new_location);
        } else {
            q_guard.extend(replan.into_iter().map(|spec| QueuedChunk {
                spec,
                force_master: false,
                epoch: new_epoch,
            }));
        }
        shared
            .progress
            .total_chunks
            .store(q_guard.len() as u64, Ordering::Release);
        let old_tok = {
            let mut cancel_guard = shared.epoch_cancel.lock().await;
            std::mem::replace(&mut *cancel_guard, (new_epoch, outer_cancel.child_token())).1
        };
        old_tok.cancel();
        if new_size.is_some() {
            // Reconcile while `q_guard` is still held so replacement-epoch workers cannot
            // spawn and enter `WaitingRateLimit` before superseded rate-limit state is cleared.
            self.reconcile_shared_rate_limit(shared, outer_cancel)
                .await?;
        }
        // Publish the reset under the same locks so subscribers observe the
        // replacement epoch's zeroed counters before any new commits.
        self.emit_progress_snapshot(shared, 0, true).await;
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
                &[],
                TransferState::Running,
                None,
                None,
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
            location: shared.endpoint.location.read().await.clone(),
            ..shared.media.clone()
        };
        self.storage
            .update_task_media(shared.task_id, &media, total_size, None, now_unix_ms())
            .await?;
        Ok(())
    }

    pub(super) async fn emit_progress_snapshot(
        &self,
        shared: &DownloadSharedState,
        bytes_done: u64,
        force: bool,
    ) {
        let total_bytes = shared.total_size.load(Ordering::Acquire);
        let dc_id = shared.endpoint.effective_dc().await;
        let state_guard = shared.task_state.lock().await;
        self.emit_progress(ProgressParams {
            task_id: shared.task_id,
            namespace: &shared.namespace,
            kind: TransferKind::Download,
            state: *state_guard,
            bytes_done,
            resumed_bytes: shared.progress.resumed_bytes.load(Ordering::Acquire),
            total_bytes,
            chunks_done: shared.progress.chunks_done.load(Ordering::Acquire),
            total_chunks: shared.progress.total_chunks.load(Ordering::Acquire),
            started_at: shared.progress.started_at,
            active_workers: shared.progress.active_workers.load(Ordering::Acquire) as usize,
            target_workers: self
                .pool
                .adaptive()
                .target_workers(dc_id, self.config.app.threads),
            force,
        });
    }
}
