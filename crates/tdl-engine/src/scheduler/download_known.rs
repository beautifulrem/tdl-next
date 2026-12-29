mod driver;
mod recovery;

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

use bytes::Bytes;
use tdl_core::{
    ChunkAlign, ChunkBitmap, ChunkSpec, MediaDescriptor, Namespace, TransferId, TransferState,
    TransferTask,
};
use tdl_protocol::DownloadChunk;
use tokio::sync::{Mutex, RwLock};

use super::download_common::{
    ChunkEndpointState, ChunkRequest, ChunkRetryCounters, ChunkRetryPolicy, FetchAttempt,
    fetch_chunk_resilient,
};
use super::resume::plan_gap_in_file;
use super::{ActiveWorkerGuard, KernelDownloadRequest, StagedDownload, TransferKernel};
use crate::CancelToken;
use crate::disk::{BoundedDiskWriter, StagingOpenMode, StagingPaths, VerifiedHeader};
use crate::error::EngineError;
use crate::scheduler::retry::FloodHandler;

pub(super) enum KnownDownloadOutcome {
    Staged(StagedDownload),
    SwitchToStream {
        location: tdl_protocol::FileLocation,
        refreshes_used: u32,
    },
}

enum KnownInnerOutcome {
    Completed {
        final_total: u64,
        final_resumed: u64,
        mtime: Option<i32>,
        shared: Option<Arc<DownloadSharedState>>,
    },
    SwitchToStream {
        location: tdl_protocol::FileLocation,
        refreshes_used: u32,
    },
}

/// A payload's requests and their cancellation token are replaced together.
/// The driver reads the epoch while holding the same lock.
struct ChunkQueue {
    pending: VecDeque<ChunkRequest>,
    cancel: CancelToken,
}

struct WorkerError {
    err: EngineError,
    /// Epoch of the fetch when `err` came from `fetch_chunk_resilient`; `None` for refresh/commit
    /// errors so real storage/IO failures still abort the transfer immediately.
    stale_fetch_epoch: Option<u64>,
}

// Only fetch errors can be superseded by a new payload epoch.
impl From<EngineError> for WorkerError {
    fn from(err: EngineError) -> Self {
        Self {
            err,
            stale_fetch_epoch: None,
        }
    }
}

struct DownloadProgress {
    chunks_done: AtomicU64,
    total_chunks: AtomicU64,
    active_workers: AtomicU64,
    started_at: Instant,
    resumed_bytes: AtomicU64,
}

fn staging_mode(
    task: &TransferTask,
    total_size: u64,
    resumed_bytes: u64,
    verified_header: Option<VerifiedHeader>,
    restart: bool,
) -> StagingOpenMode {
    let has_resume = resumed_bytes > 0 && !restart;
    if has_resume {
        let min_len = task.bitmap.ranges().last().map_or(0, |r| r.end);
        let header_end = total_size.min(4096);
        let verified_header =
            verified_header.filter(|_| header_end > 0 && task.bitmap.contains_range(0, header_end));
        let header_ranges = if verified_header.is_none() && header_end > 0 {
            task.bitmap
                .ranges()
                .iter()
                .filter(|r| r.start < header_end)
                .map(|r| tdl_core::ByteRange {
                    start: r.start,
                    end: r.end.min(header_end),
                })
                .collect()
        } else {
            Vec::new()
        };
        StagingOpenMode::Resume {
            header_ranges,
            min_len,
            verified_header,
        }
    } else {
        StagingOpenMode::Fresh
    }
}

/// Shared concurrent state for a multi-worker known-size download.
///
/// Lock acquisition order (strictly preserved to prevent deadlocks):
/// 1. `endpoint.refresh_lock` -> `size_epoch_lock` -> `bitmap` -> `queue` -> `task_state`
///    (`task_state` is always released before awaiting DC cooldowns)
struct DownloadSharedState {
    task_id: TransferId,
    attempt_cancel: CancelToken,
    namespace: Namespace,
    part_size: i32,
    align: ChunkAlign,
    total_size: AtomicU64,
    /// The requested media; its location and size are stale once `endpoint` / `total_size` move.
    media: MediaDescriptor,
    endpoint: ChunkEndpointState,
    bitmap: Mutex<ChunkBitmap>,
    queue: Mutex<ChunkQueue>,
    size_epoch_lock: RwLock<()>,
    reset_epoch: AtomicU64,
    refresh_count: AtomicU32,
    progress: DownloadProgress,
    /// The first non-zero server mtime seen in the current payload epoch (`0` = unset).
    mtime: AtomicI32,
    task_state: Mutex<TransferState>,
    header_flushed: AtomicBool,
    /// Set by `refresh_file_ref_single_flight` when a payload swap produces an unknown size.
    switch_to_stream: Mutex<Option<tdl_protocol::FileLocation>>,
    takeout_id: Option<tdl_core::TakeoutSessionId>,
}

impl DownloadSharedState {
    /// Copies in-memory fallback state when `get_task` fails or returns no row.
    /// Holds `bitmap` while reading `total_size` so `task.media.size` comes from
    /// the same payload epoch as `task.bitmap` without copying stale `self.media`.
    async fn sync_fallback_task(&self, task: &mut TransferTask) {
        let (bitmap, total_size) = {
            let bitmap = self.bitmap.lock().await;
            (bitmap.clone(), self.total_size.load(Ordering::Acquire))
        };
        task.bitmap = bitmap;
        if let Some(media) = &mut task.media {
            media.size = (total_size > 0).then_some(total_size);
        }
        task.state = *self.task_state.lock().await;
    }

    async fn requeue_short_read(
        &self,
        spec: ChunkRequest,
        covered_end: u64,
        spec_end: u64,
        total_size: u64,
    ) -> Result<(), EngineError> {
        let need_master_fallback =
            !covered_end.is_multiple_of(self.align.bytes()) || covered_end <= spec.offset;
        if need_master_fallback && spec.force_master {
            return Err(EngineError::Integrity(format!(
                "master DC returned short chunk at offset {} (covered_end={covered_end}, spec_end={spec_end})",
                spec.offset
            )));
        }
        let rem_specs = plan_gap_in_file(
            covered_end,
            spec_end,
            total_size,
            self.part_size,
            self.align,
        )?;
        if !rem_specs.is_empty() {
            self.progress
                .total_chunks
                .fetch_add(rem_specs.len() as u64, Ordering::Relaxed);
            let mut queue = self.queue.lock().await;
            for spec in rem_specs.into_iter().rev() {
                queue.pending.push_front(ChunkRequest {
                    force_master: need_master_fallback,
                    ..spec.into()
                });
            }
        }

        Ok(())
    }

    fn new(
        kernel: &TransferKernel,
        req: &KernelDownloadRequest,
        task: &TransferTask,
        total_size: u64,
        verified_header_crc: Option<u32>,
        initial_chunks: Vec<ChunkSpec>,
        cancel: &CancelToken,
    ) -> Self {
        let total_chunks = initial_chunks.len() as u64;
        let resumed_bytes = task.bitmap.completed_bytes();
        let header_end = total_size.min(4096);
        let header_already_persisted = verified_header_crc.is_some()
            && header_end > 0
            && task.bitmap.contains_range(0, header_end);
        Self {
            task_id: task.id,
            attempt_cancel: cancel.clone(),
            namespace: req.namespace.clone(),
            part_size: kernel.config.app.part_size,
            align: kernel.config.align,
            total_size: AtomicU64::new(total_size),
            media: req.media.clone(),
            endpoint: ChunkEndpointState::new(req.media.location.clone()),
            bitmap: Mutex::new(task.bitmap.clone()),
            queue: Mutex::new(ChunkQueue {
                pending: initial_chunks.into_iter().map(ChunkRequest::from).collect(),
                cancel: cancel.child_token(),
            }),
            size_epoch_lock: RwLock::new(()),
            reset_epoch: AtomicU64::new(0),
            refresh_count: AtomicU32::new(0),
            progress: DownloadProgress {
                chunks_done: AtomicU64::new(0),
                total_chunks: AtomicU64::new(total_chunks),
                active_workers: AtomicU64::new(0),
                started_at: Instant::now(),
                resumed_bytes: AtomicU64::new(resumed_bytes),
            },
            mtime: AtomicI32::new(0),
            task_state: Mutex::new(task.state),
            header_flushed: AtomicBool::new(header_already_persisted),
            switch_to_stream: Mutex::new(None),
            takeout_id: req.takeout.as_ref().map(|t| t.id()),
        }
    }
}

impl TransferKernel {
    pub(super) async fn run_known_size_download(
        &self,
        req: &KernelDownloadRequest,
        task: &mut TransferTask,
        paths: &StagingPaths,
        total_size: u64,
        verified_header: Option<VerifiedHeader>,
        cancel: &CancelToken,
    ) -> Result<KnownDownloadOutcome, EngineError> {
        let resumed_bytes = task.bitmap.completed_bytes();
        let verified_header_crc = verified_header.as_ref().map(|h| h.crc);
        let open_mode = staging_mode(
            task,
            total_size,
            resumed_bytes,
            verified_header,
            req.restart,
        );
        let writer = Arc::new(
            BoundedDiskWriter::open_with_mode(
                paths.clone(),
                total_size,
                open_mode,
                &self.config.disk,
            )
            .await?,
        );

        let res = self
            .run_known_size_download_inner(
                req,
                task,
                &writer,
                total_size,
                verified_header_crc,
                cancel,
            )
            .await;
        match res {
            Ok(KnownInnerOutcome::Completed {
                final_total,
                final_resumed,
                mtime,
                shared,
            }) => {
                let raw_writer = Arc::try_unwrap(writer).map_err(|_| {
                    EngineError::Io("disk writer still held after workers finished".into())
                })?;
                let final_progress = if let Some(shared) = shared {
                    let dc_id = shared.endpoint.effective_dc().await;
                    self.download_progress(&shared, final_total, dc_id, TransferState::Completed)
                } else {
                    let mut snap = crate::events::TaskProgressSnapshot::queued(
                        task.id,
                        req.namespace.clone(),
                        tdl_core::TransferKind::Download,
                        0,
                        tdl_core::now_unix_ms(),
                    );
                    snap.state = TransferState::Completed;
                    snap
                };
                Ok(KnownDownloadOutcome::Staged(StagedDownload {
                    writer: raw_writer,
                    final_progress,
                    resumed_bytes: final_resumed,
                    mtime,
                }))
            }
            Ok(KnownInnerOutcome::SwitchToStream {
                location,
                refreshes_used,
            }) => {
                if let Ok(raw_writer) = Arc::try_unwrap(writer) {
                    raw_writer.close().await;
                }
                Ok(KnownDownloadOutcome::SwitchToStream {
                    location,
                    refreshes_used,
                })
            }
            Err(err) => {
                if let Ok(raw_writer) = Arc::try_unwrap(writer) {
                    raw_writer.close().await;
                }
                Err(err)
            }
        }
    }

    async fn run_known_size_download_inner(
        &self,
        req: &KernelDownloadRequest,
        task: &mut TransferTask,
        writer: &Arc<BoundedDiskWriter>,
        total_size: u64,
        verified_header_crc: Option<u32>,
        cancel: &CancelToken,
    ) -> Result<KnownInnerOutcome, EngineError> {
        if total_size == 0 {
            return Ok(KnownInnerOutcome::Completed {
                final_total: 0,
                final_resumed: 0,
                mtime: None,
                shared: None,
            });
        }

        let resumed_bytes = task.bitmap.completed_bytes();
        let initial_chunks = task
            .bitmap
            .missing_aligned_chunks(self.config.app.part_size, self.config.align)?;
        let shared = Arc::new(DownloadSharedState::new(
            self,
            req,
            task,
            total_size,
            verified_header_crc,
            initial_chunks,
            cancel,
        ));
        if resumed_bytes > 0 {
            self.emit_progress_snapshot(&shared, resumed_bytes, true)
                .await;
        }

        match self.drive_chunks(&shared, writer, cancel).await {
            Ok(Some(location)) => {
                task.bitmap = ChunkBitmap::new(0);
                task.media = Some(MediaDescriptor {
                    size: None,
                    location: location.clone(),
                    ..shared.media.clone()
                });
                self.reconcile_rate_limit_and_flush(task).await?;
                return Ok(KnownInnerOutcome::SwitchToStream {
                    location,
                    refreshes_used: shared.refresh_count.load(Ordering::Acquire),
                });
            }

            Err(err) => {
                self.flush_interrupted_progress(task.id).await;
                // The row includes the bitmap overlay and any transition that
                // committed before a worker was aborted. Shared state can lag both.
                match self.storage.get_task(task.id).await {
                    Ok(Some(stored)) => *task = stored,
                    result => {
                        if let Err(error) = result {
                            tracing::warn!(task_id = %task.id, %error, "using in-memory download progress");
                        }
                        shared.sync_fallback_task(task).await;
                    }
                }
                let dc_id = shared.endpoint.effective_dc().await;
                // Keep worker counters paired with the in-memory byte count.
                // Reconciliation can then detect a later SQLite commit.
                let snapshot = self.download_progress(
                    &shared,
                    shared.bitmap.lock().await.completed_bytes(),
                    dc_id,
                    task.state,
                );
                self.pool.bus().reconcile_interrupted(
                    task,
                    Some(snapshot),
                    shared.part_size,
                    shared.align,
                );
                return Err(err);
            }

            Ok(None) => {}
        }
        let final_total = shared.total_size.load(Ordering::Acquire);
        let final_resumed = shared.progress.resumed_bytes.load(Ordering::Acquire);
        task.bitmap = shared.bitmap.lock().await.clone();
        task.state = *shared.task_state.lock().await;
        let mtime = match shared.mtime.load(Ordering::Acquire) {
            m if m > 0 => Some(m),
            _ => None,
        };

        self.clear_rate_limit_and_flush(task).await?;

        Ok(KnownInnerOutcome::Completed {
            final_total,
            final_resumed,
            mtime,
            shared: Some(shared),
        })
    }

    async fn process_chunk_spec(
        &self,
        shared: Arc<DownloadSharedState>,
        writer: Arc<BoundedDiskWriter>,
        req: ChunkRequest,
        epoch: u64,
        epoch_cancel: CancelToken,
        outer_cancel: CancelToken,
    ) -> Result<(), WorkerError> {
        let superseded = || shared.reset_epoch.load(Ordering::Acquire) != epoch;
        shared
            .progress
            .active_workers
            .fetch_add(1, Ordering::AcqRel);
        let _guard = ActiveWorkerGuard(&shared.progress.active_workers);

        let policy = ChunkRetryPolicy {
            takeout_id: shared.takeout_id,
            max_retries: self.config.max_chunk_retries,
            max_flood_retries: self.config.max_flood_retries(),
            overwrite_cdn: false,
        };
        let mut flood_handler = FloodHandler::Shared {
            kernel: self,
            task_id: shared.task_id,
            state: &shared.task_state,
        };
        let mut counters = ChunkRetryCounters::default();
        while !superseded() {
            match fetch_chunk_resilient(
                &self.pool,
                &shared.endpoint,
                req,
                &policy,
                &mut counters,
                &mut flood_handler,
                &epoch_cancel,
            )
            .await
            {
                Err(err @ (EngineError::Storage(_) | EngineError::Io(_))) => {
                    return Err(err.into());
                }
                Err(err) => {
                    if !outer_cancel.is_cancelled() && superseded() {
                        return Ok(());
                    }
                    let stale_fetch_epoch = (!err.is_canceled()).then_some(epoch);
                    return Err(WorkerError {
                        err,
                        stale_fetch_epoch,
                    });
                }
                Ok(FetchAttempt::Chunk { chunk, .. }) => {
                    return self
                        .commit_known_chunk(&shared, &writer, req, epoch, chunk)
                        .await
                        .map_err(WorkerError::from);
                }
                Ok(FetchAttempt::FileMigrated) => {
                    // Serializes with a file reference refresh persisting its own location.
                    let _bm = shared.bitmap.lock().await;
                    if superseded() {
                        return Ok(());
                    }
                    self.persist_download_media(&shared).await?;
                }
                Ok(FetchAttempt::FileReferenceExpired { attempt_epoch }) => {
                    if superseded() {
                        return Ok(());
                    }
                    if let Err(err) = self
                        .refresh_file_ref_single_flight(
                            &shared,
                            &writer,
                            attempt_epoch,
                            &epoch_cancel,
                            &outer_cancel,
                        )
                        .await
                    {
                        if err.is_canceled() && !outer_cancel.is_cancelled() && superseded() {
                            return Ok(());
                        }
                        return Err(err.into());
                    }
                }
            }
        }
        Ok(())
    }

    async fn commit_known_chunk(
        &self,
        shared: &DownloadSharedState,
        writer: &BoundedDiskWriter,
        spec: ChunkRequest,
        epoch: u64,
        chunk: DownloadChunk,
    ) -> Result<(), EngineError> {
        {
            let _size_guard = shared.size_epoch_lock.read().await;
            if shared.reset_epoch.load(Ordering::Acquire) != epoch {
                return Ok(());
            }
            let total_size = shared.total_size.load(Ordering::Acquire);
            if chunk.mtime > 0 {
                let _ = shared.mtime.compare_exchange(
                    0,
                    chunk.mtime,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }

            let spec_end = spec
                .offset
                .saturating_add(spec.limit as u64)
                .min(total_size);
            if chunk.bytes.is_empty() {
                if spec.offset < total_size {
                    return Err(EngineError::Integrity(format!(
                        "unexpected empty chunk at offset {} (total_size={total_size})",
                        spec.offset
                    )));
                }
                return Ok(());
            }
            if chunk.offset != spec.offset {
                return Err(EngineError::Protocol(format!(
                    "unexpected download chunk offset {} (expected {})",
                    chunk.offset, spec.offset
                )));
            }

            let max_expected_len = spec_end.saturating_sub(spec.offset) as usize;
            let mut payload = chunk.bytes;
            if payload.len() > max_expected_len {
                payload.truncate(max_expected_len);
            }
            if payload.is_empty() {
                return Ok(());
            }

            let written_len = payload.len() as u64;
            let payload = Bytes::from(payload);
            let crc_opt = writer
                .write_download_chunk(spec.offset, payload.clone())
                .await?;
            // Keep the bitmap and counter in step with the storage queue.
            // Cancellation can stop a worker at any subsequent await,
            // including the first header flush and short-read replanning.
            let mut bm = shared.bitmap.lock().await;
            self.storage
                .mark_download_chunk_done(
                    shared.task_id,
                    total_size,
                    spec.offset,
                    &payload,
                    crc_opt,
                    tdl_core::now_unix_ms(),
                )
                .await?;
            bm.mark_range_done(spec.offset, written_len);
            shared.progress.chunks_done.fetch_add(1, Ordering::Relaxed);
            if crc_opt.is_some()
                && !shared.header_flushed.swap(true, Ordering::AcqRel)
                && !bm.is_complete()
            {
                self.storage.flush().await?;
            }

            let covered_end = spec.offset.saturating_add(written_len);
            if covered_end < spec_end {
                shared
                    .requeue_short_read(spec, covered_end, spec_end, total_size)
                    .await?;
            }
            self.emit_progress_snapshot(shared, bm.completed_bytes(), false)
                .await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tdl_core::{OriginRef, TransferKind};
    use tdl_protocol::FileLocation;

    use super::*;
    use crate::events::{EngineEvent, EngineEventBus, TaskProgressSnapshot};

    fn test_media(size: Option<u64>) -> MediaDescriptor {
        MediaDescriptor {
            origin: OriginRef::Unknown,
            file_name: Some("sample.bin".into()),
            mime_type: None,
            size,
            location: FileLocation::Document {
                dc_id: 2,
                id: 42,
                access_hash: 7,
                file_reference: vec![1, 2, 3],
                thumb_size: None,
            },
        }
    }

    fn test_shared(task: &TransferTask, media: MediaDescriptor) -> DownloadSharedState {
        let total_size = task.bitmap.total_size();
        let cancel = CancelToken::new();
        DownloadSharedState {
            task_id: task.id,
            attempt_cancel: cancel.clone(),
            namespace: task.namespace.clone(),
            part_size: 4096,
            align: ChunkAlign::Standard4KiB,
            total_size: AtomicU64::new(total_size),
            media: media.clone(),
            endpoint: ChunkEndpointState::new(media.location),
            bitmap: Mutex::new(task.bitmap.clone()),
            queue: Mutex::new(ChunkQueue {
                pending: VecDeque::new(),
                cancel: cancel.child_token(),
            }),
            size_epoch_lock: RwLock::new(()),
            reset_epoch: AtomicU64::new(0),
            refresh_count: AtomicU32::new(0),
            progress: DownloadProgress {
                chunks_done: AtomicU64::new(0),
                total_chunks: AtomicU64::new(total_size.div_ceil(4096)),
                active_workers: AtomicU64::new(0),
                started_at: Instant::now(),
                resumed_bytes: AtomicU64::new(0),
            },
            mtime: AtomicI32::new(0),
            task_state: Mutex::new(task.state),
            header_flushed: AtomicBool::new(false),
            switch_to_stream: Mutex::new(None),
            takeout_id: None,
        }
    }

    fn test_snapshot(
        task_id: TransferId,
        bytes_done: u64,
        total_bytes: u64,
    ) -> TaskProgressSnapshot {
        TaskProgressSnapshot {
            task_id,
            namespace: Namespace::default(),
            kind: TransferKind::Download,
            state: TransferState::Running,
            bytes_done,
            total_bytes,
            chunks_done: 0,
            total_chunks: total_bytes.div_ceil(4096),
            bytes_per_sec: 0,
            eta_seconds: None,
            active_workers: 1,
            target_workers: 1,
            updated_at_ms: 500,
        }
    }

    #[tokio::test]
    async fn fallback_sync_updates_media_size_from_shared_epoch() {
        let initial_media = test_media(Some(16_384));
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 16_384, 100);
        task.state = TransferState::Running;
        task.media = Some(initial_media.clone());
        let shared = test_shared(&task, initial_media);

        // Simulate a known-to-unknown reset where shared.bitmap and shared.total_size
        // move to 0 while shared.media and local task.media still hold the old size.
        {
            let mut bm = shared.bitmap.lock().await;
            shared.total_size.store(0, Ordering::Release);
            *bm = ChunkBitmap::new(0);
        }
        shared.sync_fallback_task(&mut task).await;
        assert_eq!(task.bitmap.total_size(), 0);
        assert_eq!(task.media.as_ref().and_then(|m| m.size), None);

        let bus = EngineEventBus::new(16, Duration::ZERO);
        bus.emit_progress(test_snapshot(task.id, 4_096, 16_384), true);
        let mut rx = bus.subscribe();

        let fallback_sample = test_snapshot(task.id, 0, 0);
        bus.reconcile_interrupted(&task, Some(fallback_sample), shared.part_size, shared.align);
        let row = &bus.task_snapshots()[0];
        assert_eq!(
            (row.bytes_done, row.total_bytes, row.total_chunks),
            (0, 0, 0)
        );
        assert!(matches!(rx.try_recv(), Ok(EngineEvent::TransferProgress(p)) if &p == row));

        // Simulate a known-to-known resize to 8,192 bytes in the same fallback helper.
        {
            let mut bm = shared.bitmap.lock().await;
            shared.total_size.store(8_192, Ordering::Release);
            *bm = ChunkBitmap::new(8_192);
        }
        shared.sync_fallback_task(&mut task).await;
        assert_eq!(task.bitmap.total_size(), 8_192);
        assert_eq!(task.media.as_ref().and_then(|m| m.size), Some(8_192));

        let resized_sample = test_snapshot(task.id, 0, 8_192);
        bus.reconcile_interrupted(&task, Some(resized_sample), shared.part_size, shared.align);
        let row = &bus.task_snapshots()[0];
        assert_eq!(
            (row.bytes_done, row.total_bytes, row.total_chunks),
            (0, 8_192, 2)
        );
    }
}
