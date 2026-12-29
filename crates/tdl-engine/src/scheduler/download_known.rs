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
                        task.bitmap = shared.bitmap.lock().await.clone();
                        task.state = *shared.task_state.lock().await;
                    }
                }
                let dc_id = shared.endpoint.effective_dc().await;
                let mut snapshot = self.download_progress(
                    &shared,
                    task.bitmap.completed_bytes(),
                    dc_id,
                    task.state,
                );
                reconcile_interrupted_snapshot(&mut snapshot, task, shared.part_size, shared.align);
                self.pool.bus().reconcile_interrupted(task, Some(snapshot));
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

/// Reconciles an interrupted download's progress sample against the committed
/// SQLite row when a payload reset cleared the bitmap before shared counters updated.
fn reconcile_interrupted_snapshot(
    snapshot: &mut crate::events::TaskProgressSnapshot,
    task: &TransferTask,
    part_size: i32,
    align: ChunkAlign,
) {
    if task.bitmap.completed_bytes() != 0 {
        return;
    }
    let total = task.bitmap.total_size();
    snapshot.total_bytes = if total > 0 {
        total
    } else {
        task.media
            .as_ref()
            .and_then(|media| media.size)
            .unwrap_or_default()
    };
    snapshot.chunks_done = 0;
    snapshot.total_chunks = task
        .bitmap
        .missing_aligned_chunks(part_size, align)
        .map_or(0, |chunks| chunks.len() as u64);
    snapshot.bytes_per_sec = 0;
    snapshot.eta_seconds = None;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tdl_core::{ChunkAlign, ChunkBitmap, Namespace, TransferKind, TransferState, TransferTask};

    use super::reconcile_interrupted_snapshot;
    use crate::events::{EngineEvent, EngineEventBus, TaskProgressSnapshot};

    fn download_snapshot(
        task: &TransferTask,
        bytes_done: u64,
        total_bytes: u64,
        chunks_done: u64,
        total_chunks: u64,
    ) -> TaskProgressSnapshot {
        TaskProgressSnapshot {
            task_id: task.id,
            namespace: task.namespace.clone(),
            kind: TransferKind::Download,
            state: task.state,
            bytes_done,
            total_bytes,
            chunks_done,
            total_chunks,
            bytes_per_sec: 4_096,
            eta_seconds: Some(2),
            active_workers: 1,
            target_workers: 1,
            updated_at_ms: 500,
        }
    }

    #[test]
    fn interrupted_zero_byte_reset_recomputes_total_chunks_for_resumed_and_fresh_tasks() {
        let part_size = 4_096;
        let align = ChunkAlign::Standard4KiB;

        // 1. Resumed-with-commits + same-size reset interrupted before shared counters updated:
        //    previous attempt committed 2 of 4 chunks, so resumed shared.total_chunks was 2.
        let bus = EngineEventBus::new(16, Duration::ZERO);
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 16_384, 300);
        task.state = TransferState::Running;
        bus.emit_progress(download_snapshot(&task, 8_192, 16_384, 0, 2), true);
        let mut rx = bus.subscribe();

        let mut sample = download_snapshot(&task, 0, 16_384, 0, 2);
        reconcile_interrupted_snapshot(&mut sample, &task, part_size, align);
        assert_eq!(
            (
                sample.total_bytes,
                sample.bytes_done,
                sample.chunks_done,
                sample.total_chunks,
                sample.bytes_per_sec,
                sample.eta_seconds,
            ),
            (16_384, 0, 0, 4, 0, None)
        );
        bus.reconcile_interrupted(&task, Some(sample));
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineEvent::TransferProgress(p))
                if p.bytes_done == 0 && p.total_bytes == 16_384 && p.chunks_done == 0 && p.total_chunks == 4
        ));
        assert_eq!(bus.task_snapshots()[0].total_chunks, 4);

        // 2. Resumed-with-commits + different-size reset interrupted before shared counters updated.
        task.bitmap = ChunkBitmap::new(12_288);
        let mut sample = download_snapshot(&task, 0, 16_384, 1, 2);
        reconcile_interrupted_snapshot(&mut sample, &task, part_size, align);
        assert_eq!(
            (sample.total_bytes, sample.chunks_done, sample.total_chunks),
            (12_288, 0, 3)
        );
        bus.reconcile_interrupted(&task, Some(sample));
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineEvent::TransferProgress(p))
                if p.bytes_done == 0 && p.total_bytes == 12_288 && p.chunks_done == 0 && p.total_chunks == 3
        ));

        // 3. No-commits case: fresh download interrupted with 0 completed bytes keeps full plan (4).
        let mut fresh =
            TransferTask::new(Namespace::default(), TransferKind::Download, 16_384, 300);
        fresh.state = TransferState::Running;
        let mut sample = download_snapshot(&fresh, 0, 16_384, 0, 4);
        reconcile_interrupted_snapshot(&mut sample, &fresh, part_size, align);
        assert_eq!(
            (sample.total_bytes, sample.chunks_done, sample.total_chunks),
            (16_384, 0, 4)
        );

        // 4. Non-zero committed progress preserves shared chunk counters.
        let mut committed =
            TransferTask::new(Namespace::default(), TransferKind::Download, 16_384, 300);
        committed.state = TransferState::Running;
        committed.bitmap.mark_range_done(0, 8_192);
        let mut sample = download_snapshot(&committed, 8_192, 16_384, 1, 2);
        reconcile_interrupted_snapshot(&mut sample, &committed, part_size, align);
        assert_eq!(
            (
                sample.chunks_done,
                sample.total_chunks,
                sample.bytes_per_sec,
                sample.eta_seconds,
            ),
            (1, 2, 4_096, Some(2))
        );
    }
}
