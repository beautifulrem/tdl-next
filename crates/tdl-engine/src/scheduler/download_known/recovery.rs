use std::sync::atomic::Ordering;

use tdl_core::{ChunkBitmap, MediaDescriptor, TransferKind, TransferState};

use super::{DownloadSharedState, QueuedChunk};
use crate::CancelToken;
use crate::disk::BoundedDiskWriter;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};
use crate::scheduler::download_common::{FloodStateTarget, ProgressParams};
use crate::scheduler::resume::same_download_payload;
use crate::scheduler::{TransferKernel, now_unix_ms, select_matching_media};

impl TransferKernel {
    pub(super) async fn refresh_file_ref_single_flight(
        &self,
        shared: &DownloadSharedState,
        writer: &BoundedDiskWriter,
        observed_epoch: u64,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let _guard = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(EngineError::Canceled),
            guard = shared.endpoint.refresh_lock.lock() => guard,
        };
        if shared.endpoint.refresh_epoch.load(Ordering::Acquire) != observed_epoch {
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
        let mut flood_target = FloodStateTarget::Shared(&shared.task_state);
        let refreshed = self
            .refresh_file_reference_with_flood_retry(
                shared.task_id,
                &shared.media.origin,
                max_flood_retries,
                &mut flood_target,
                cancel,
            )
            .await?;
        let current_loc = shared.endpoint.location.read().await.clone();
        let chosen = select_matching_media(&refreshed, &current_loc).ok_or_else(|| {
            EngineError::NotFound("refreshed origin returned no matching media".into())
        })?;

        let old_total = shared.total_size.load(Ordering::Acquire);
        let payload_changed = !same_download_payload(&current_loc, &chosen.location);
        let new_total = chosen.size.unwrap_or(old_total);
        if new_total != old_total || payload_changed {
            let _size_write = shared.size_epoch_lock.write().await;
            let mut bm_guard = shared.bitmap.lock().await;
            let mut q_guard = shared.queue.lock().await;
            writer.reset_total_size(new_total).await?;
            *shared.endpoint.location.write().await = chosen.location;
            *shared.endpoint.cdn_redirect.write().await = None;
            shared.total_size.store(new_total, Ordering::Release);
            shared.resumed_bytes.store(0, Ordering::Release);
            let new_epoch = shared.reset_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            let now_ms = now_unix_ms();
            let new_bm = ChunkBitmap::new(new_total);
            let replan = new_bm.missing_aligned_chunks(shared.part_size, shared.align)?;
            self.storage
                .reset_bitmap(shared.task_id, new_total, now_ms)
                .await?;
            self.persist_download_media(shared).await?;
            *bm_guard = new_bm;
            q_guard.clear();
            q_guard.extend(replan.into_iter().map(|spec| QueuedChunk {
                spec,
                force_master: false,
                epoch: new_epoch,
            }));
            shared.chunks_done.store(0, Ordering::Release);
            shared.header_flushed.store(false, Ordering::Release);
            shared
                .total_chunks
                .store((q_guard.len() as u64).max(1), Ordering::Release);
            shared
                .endpoint
                .refresh_epoch
                .fetch_add(1, Ordering::Release);
        } else {
            let _bm = shared.bitmap.lock().await;
            *shared.endpoint.location.write().await = chosen.location;
            *shared.endpoint.cdn_redirect.write().await = None;
            let _ = self.persist_download_media(shared).await;
            shared
                .endpoint
                .refresh_epoch
                .fetch_add(1, Ordering::Release);
        }

        self.pool.bus().emit(EngineEvent::LogNotice {
            level: NoticeLevel::Info,
            task_id: Some(shared.task_id),
            message: "refreshed expired file reference".to_string(),
        });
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
        state: TransferState,
        force: bool,
    ) {
        let total_bytes = shared.total_size.load(Ordering::Acquire);
        let dc_id = shared.endpoint.effective_dc().await;
        self.emit_progress(ProgressParams {
            task_id: shared.task_id,
            namespace: &shared.namespace,
            kind: TransferKind::Download,
            state,
            bytes_done,
            resumed_bytes: shared.resumed_bytes.load(Ordering::Acquire),
            total_bytes,
            chunks_done: shared.chunks_done.load(Ordering::Acquire),
            total_chunks: shared.total_chunks.load(Ordering::Acquire),
            started_at: shared.started_at,
            eta_override: None,
            active_workers: shared.active_workers.load(Ordering::Acquire) as usize,
            target_workers: self
                .pool
                .adaptive()
                .target_workers(dc_id, self.config.app.threads),
            force,
        });
    }
}
