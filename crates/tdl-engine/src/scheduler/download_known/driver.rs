use std::sync::Arc;
use std::sync::atomic::Ordering;

use tdl_protocol::FileLocation;
use tokio::task::JoinSet;

use super::{ChunkRequest, DownloadSharedState, WorkerError};
use crate::CancelToken;
use crate::disk::BoundedDiskWriter;
use crate::error::EngineError;
use crate::scheduler::TransferKernel;

type Workers = JoinSet<Result<(), WorkerError>>;

impl TransferKernel {
    /// Stop and join every outstanding write before the caller settles the task.
    pub(super) async fn drive_chunks(
        &self,
        shared: &Arc<DownloadSharedState>,
        writer: &Arc<BoundedDiskWriter>,
        cancel: &CancelToken,
    ) -> Result<Option<FileLocation>, EngineError> {
        let mut workers = JoinSet::new();
        let outcome = self
            .schedule_chunks(shared, writer, cancel, &mut workers)
            .await;
        workers.shutdown().await;
        outcome
    }

    async fn schedule_chunks(
        &self,
        shared: &Arc<DownloadSharedState>,
        writer: &Arc<BoundedDiskWriter>,
        cancel: &CancelToken,
        workers: &mut Workers,
    ) -> Result<Option<FileLocation>, EngineError> {
        loop {
            if let Some(location) = shared.switch_to_stream.lock().await.take() {
                return Ok(Some(location));
            }
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            self.fill_workers(shared, writer, cancel, workers).await;
            if workers.is_empty() {
                if let Some(location) = shared.switch_to_stream.lock().await.take() {
                    return Ok(Some(location));
                }
                if !self.replan_chunks(shared).await? {
                    return Ok(None);
                }
                continue;
            }
            let result = tokio::select! {
                Some(result) = workers.join_next() => result,
                () = cancel.cancelled() => return Err(EngineError::Canceled),
            };
            let Err(failure) =
                result.map_err(|err| EngineError::Io(format!("chunk worker panicked: {err}")))?
            else {
                continue;
            };
            if failure.err.is_canceled() || cancel.is_cancelled() {
                return Err(failure.err);
            }
            // A payload replacement can invalidate an earlier fetch error.
            if let Some(location) = shared.switch_to_stream.lock().await.take() {
                return Ok(Some(location));
            }
            if failure
                .stale_fetch_epoch
                .is_none_or(|epoch| shared.reset_epoch.load(Ordering::Acquire) == epoch)
            {
                return Err(failure.err);
            }
        }
    }

    async fn fill_workers(
        &self,
        shared: &Arc<DownloadSharedState>,
        writer: &Arc<BoundedDiskWriter>,
        cancel: &CancelToken,
        workers: &mut Workers,
    ) {
        let cur_dc = shared.endpoint.effective_dc().await;
        let desired = self
            .pool
            .adaptive()
            .target_workers(cur_dc, self.config.app.threads);
        let mut queue = shared.queue.lock().await;
        let epoch = shared.reset_epoch.load(Ordering::Acquire);
        // Probe the route once for each new payload before starting siblings.
        let spawn_cap = if shared.progress.chunks_done.load(Ordering::Acquire) > 0 {
            desired
        } else {
            desired.min(1)
        };

        while workers.len() < spawn_cap {
            let Some(req) = queue.pending.pop_front() else {
                break;
            };
            let epoch_cancel = queue.cancel.clone();
            let kernel = self.clone();
            let s = Arc::clone(shared);
            let w = Arc::clone(writer);
            let outer = cancel.clone();
            workers.spawn(async move {
                kernel
                    .process_chunk_spec(s, w, req, epoch, epoch_cancel, outer)
                    .await
            });
        }
    }

    async fn replan_chunks(&self, shared: &DownloadSharedState) -> Result<bool, EngineError> {
        let replan = {
            let bm = shared.bitmap.lock().await;
            if bm.is_complete() {
                return Ok(false);
            }
            bm.missing_aligned_chunks(self.config.app.part_size, self.config.align)?
        };
        if replan.is_empty() {
            return Ok(false);
        }
        shared
            .queue
            .lock()
            .await
            .pending
            .extend(replan.into_iter().map(ChunkRequest::from));

        Ok(true)
    }
}
