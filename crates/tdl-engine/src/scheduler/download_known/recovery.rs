use std::sync::atomic::Ordering;

use tdl_core::{ChunkBitmap, TransferState};

use super::{DownloadSharedState, QueuedChunk};
use crate::cancel::CancelToken;
use crate::disk::BoundedDiskWriter;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};
use crate::scheduler::download_common::{DownloadProgressParams, FloodStateTarget};
use crate::scheduler::{TransferKernel, now_unix_ms, select_matching_media};

impl TransferKernel {
    pub(super) async fn refresh_file_ref_single_flight(
        &self,
        shared: &DownloadSharedState,
        writer: &BoundedDiskWriter,
        observed_epoch: u64,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let _guard = shared.refresh_lock.lock().await;
        if shared.refresh_epoch.load(Ordering::Acquire) != observed_epoch {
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
        let mut flood_target = FloodStateTarget::Shared {
            rate_limit_lock: &shared.rate_limit_lock,
            task_state: &shared.task_state,
        };
        let refreshed = self
            .refresh_file_reference_with_flood_retry(
                shared.task_id,
                &shared.origin,
                max_flood_retries,
                &mut flood_target,
                cancel,
            )
            .await?;
        let current_loc = shared.location.read().await.clone();
        let chosen = select_matching_media(&refreshed, &current_loc).ok_or_else(|| {
            EngineError::NotFound("refreshed origin returned no matching media".into())
        })?;

        *shared.location.write().await = chosen.location.clone();
        *shared.cdn_redirect.write().await = None;

        let old_total = shared.total_size.load(Ordering::Acquire);
        if let Some(new_total) = chosen.size
            && new_total != old_total
        {
            let _size_write = shared.size_epoch_lock.write().await;
            let header_crc = writer.set_total_size(new_total).await?;
            shared.total_size.store(new_total, Ordering::Release);
            let now_ms = now_unix_ms();
            let new_bm = ChunkBitmap::new(new_total);
            let replan = new_bm.missing_aligned_chunks(shared.part_size, shared.align)?;
            {
                let mut bm_guard = shared.bitmap.lock().await;
                let mut q_guard = shared.queue.lock().await;
                self.storage
                    .reset_bitmap(shared.task_id, new_total, now_ms)
                    .await?;
                if let Ok(Some(mut t)) = self.storage.get_task(shared.task_id).await {
                    if let Some(ref mut med) = t.media {
                        med.location = chosen.location.clone();
                        med.size = Some(new_total);
                    }
                    t.bitmap = new_bm.clone();
                    t.updated_at_ms = now_ms;
                    self.storage.upsert_task_with_crc(&t, header_crc).await?;
                }
                *bm_guard = new_bm;
                q_guard.clear();
                q_guard.extend(replan.into_iter().map(|spec| QueuedChunk {
                    spec,
                    force_master: false,
                }));
                shared
                    .total_chunks
                    .store((q_guard.len() as u64).max(1), Ordering::Release);
                shared.refresh_epoch.fetch_add(1, Ordering::Release);
            }
        } else {
            let bm = shared.bitmap.lock().await;
            if let Ok(Some(mut t)) = self.storage.get_task(shared.task_id).await {
                if let Some(ref mut med) = t.media {
                    med.location = chosen.location.clone();
                }
                t.bitmap = bm.clone();
                t.updated_at_ms = now_unix_ms();
                let _ = self.storage.upsert_task(&t).await;
            }
            shared.refresh_epoch.fetch_add(1, Ordering::Release);
        }

        self.pool.bus().emit(EngineEvent::LogNotice {
            level: NoticeLevel::Info,
            task_id: Some(shared.task_id),
            message: "refreshed expired file reference".to_string(),
        });
        Ok(())
    }

    pub(super) async fn handle_flood_wait(
        &self,
        shared: &DownloadSharedState,
        dc_id: i32,
        seconds: u32,
        premium: bool,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let mut target = FloodStateTarget::Shared {
            rate_limit_lock: &shared.rate_limit_lock,
            task_state: &shared.task_state,
        };
        self.handle_download_flood_wait(
            shared.task_id,
            &mut target,
            dc_id,
            seconds,
            premium,
            cancel,
        )
        .await
    }

    pub(super) async fn emit_progress_snapshot(
        &self,
        shared: &DownloadSharedState,
        bytes_done: u64,
        state: TransferState,
        force: bool,
    ) {
        let total_bytes = shared.total_size.load(Ordering::Acquire);
        let dc_id = shared.location.read().await.dc_id();
        self.emit_download_progress(DownloadProgressParams {
            task_id: shared.task_id,
            namespace: &shared.namespace,
            state,
            bytes_done,
            resumed_bytes: shared.resumed_bytes,
            total_bytes,
            chunks_done: shared.chunks_done.load(Ordering::Acquire),
            total_chunks: shared.total_chunks.load(Ordering::Acquire),
            started_at: shared.started_at,
            eta_seconds: None,
            active_workers: shared.active_workers.load(Ordering::Acquire) as usize,
            target_workers: self
                .pool
                .adaptive()
                .target_workers(dc_id, self.config.app.threads),
            force,
        });
    }
}
