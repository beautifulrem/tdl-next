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
use tokio::task::JoinSet;

use super::download_common::{
    ChunkEndpointState, ChunkRequest, ChunkRetryCounters, ChunkRetryPolicy, FetchAttempt,
    FloodHandler, FloodStateTarget, ProgressParams, build_progress_snapshot, fetch_chunk_resilient,
};
use super::resume::{now_unix_ms, plan_gap_in_file};
use super::{
    ActiveWorkerGuard, FinalizedDownload, KernelDownloadRequest, KernelDownloadResult,
    TransferKernel,
};
use crate::CancelToken;
use crate::disk::{BoundedDiskWriter, StagingOpenMode, StagingPaths};
use crate::error::EngineError;

pub(super) enum KnownDownloadOutcome {
    Finalized(FinalizedDownload),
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

#[derive(Debug, Clone, Copy)]
struct QueuedChunk {
    spec: ChunkSpec,
    force_master: bool,
    epoch: u64,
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

/// Shared concurrent state for a multi-worker known-size download.
///
/// Lock acquisition order (strictly preserved to prevent deadlocks):
/// 1. `endpoint.refresh_lock` -> `size_epoch_lock` -> `bitmap` -> `queue` -> `epoch_cancel` -> `task_state`
///    (`task_state` is always released before awaiting DC cooldowns)
struct DownloadSharedState {
    task_id: TransferId,
    namespace: Namespace,
    part_size: i32,
    align: ChunkAlign,
    total_size: AtomicU64,
    /// The requested media; its location and size are stale once `endpoint` / `total_size` move.
    media: MediaDescriptor,
    endpoint: ChunkEndpointState,
    bitmap: Mutex<ChunkBitmap>,
    queue: Mutex<VecDeque<QueuedChunk>>,
    size_epoch_lock: RwLock<()>,
    reset_epoch: AtomicU64,
    /// Per-epoch child token of the download's cancel token; swapped and canceled on payload swaps
    /// so obsolete epoch workers sleeping in flood/retry waits exit promptly.
    epoch_cancel: Mutex<(u64, CancelToken)>,
    refresh_count: AtomicU32,
    chunks_done: AtomicU64,
    total_chunks: AtomicU64,
    active_workers: AtomicU64,
    /// The first non-zero server mtime seen in the current payload epoch (`0` = unset).
    mtime: AtomicI32,
    task_state: Mutex<TransferState>,
    started_at: Instant,
    resumed_bytes: AtomicU64,
    header_flushed: AtomicBool,
    probe_settled: AtomicBool,
    /// Set by `refresh_file_ref_single_flight` when a payload swap produces an unknown size.
    switch_to_stream: Mutex<Option<tdl_protocol::FileLocation>>,
    takeout_id: Option<tdl_core::TakeoutSessionId>,
    max_file_ref_refreshes: u32,
    max_chunk_retries: u32,
}

impl DownloadSharedState {
    fn new(
        kernel: &TransferKernel,
        req: &KernelDownloadRequest,
        task: &TransferTask,
        total_size: u64,
        resumed_bytes: u64,
        initial_chunks: Vec<ChunkSpec>,
        cancel: &CancelToken,
    ) -> Self {
        let total_chunks = initial_chunks.len() as u64;
        Self {
            task_id: task.id,
            namespace: req.namespace.clone(),
            part_size: kernel.config.app.part_size,
            align: kernel.config.align,
            total_size: AtomicU64::new(total_size),
            media: req.media.clone(),
            endpoint: ChunkEndpointState::new(req.media.location.clone()),
            bitmap: Mutex::new(task.bitmap.clone()),
            queue: Mutex::new(
                initial_chunks
                    .into_iter()
                    .map(|spec| QueuedChunk {
                        spec,
                        force_master: false,
                        epoch: 0,
                    })
                    .collect(),
            ),
            size_epoch_lock: RwLock::new(()),
            reset_epoch: AtomicU64::new(0),
            epoch_cancel: Mutex::new((0, cancel.child_token())),
            refresh_count: AtomicU32::new(0),
            chunks_done: AtomicU64::new(0),
            total_chunks: AtomicU64::new(total_chunks),
            active_workers: AtomicU64::new(0),
            mtime: AtomicI32::new(0),
            task_state: Mutex::new(task.state),
            started_at: Instant::now(),
            resumed_bytes: AtomicU64::new(resumed_bytes),
            header_flushed: AtomicBool::new(false),
            probe_settled: AtomicBool::new(false),
            switch_to_stream: Mutex::new(None),
            takeout_id: req.takeout.as_ref().map(|t| t.id()),
            max_file_ref_refreshes: kernel.config.max_file_ref_refreshes,
            max_chunk_retries: kernel.config.max_chunk_retries,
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
        cancel: &CancelToken,
    ) -> Result<KnownDownloadOutcome, EngineError> {
        let resumed_bytes = task.bitmap.completed_bytes();
        let has_resume = resumed_bytes > 0 && !req.restart;
        let open_mode = if has_resume {
            let min_len = task.bitmap.ranges().last().map_or(0, |r| r.end);
            let header_end = total_size.min(4096);
            let header_ranges = if header_end > 0 {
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
            }
        } else {
            StagingOpenMode::Fresh
        };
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
            .run_known_size_download_inner(req, task, &writer, total_size, resumed_bytes, cancel)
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
                let dest = raw_writer.finalize(req.overwrite, mtime).await?;
                let final_progress = if let Some(shared) = shared {
                    let dc_id = shared.endpoint.effective_dc().await;
                    build_progress_snapshot(ProgressParams {
                        task_id: shared.task_id,
                        namespace: &shared.namespace,
                        kind: tdl_core::TransferKind::Download,
                        state: TransferState::Completed,
                        bytes_done: final_total,
                        resumed_bytes: shared.resumed_bytes.load(Ordering::Acquire),
                        total_bytes: shared.total_size.load(Ordering::Acquire),
                        chunks_done: shared.chunks_done.load(Ordering::Acquire),
                        total_chunks: shared.total_chunks.load(Ordering::Acquire),
                        started_at: shared.started_at,
                        active_workers: shared.active_workers.load(Ordering::Acquire) as usize,
                        target_workers: self
                            .pool
                            .adaptive()
                            .target_workers(dc_id, self.config.app.threads),
                        force: true,
                    })
                } else {
                    let mut snap = crate::events::TaskProgressSnapshot::queued(
                        task.id,
                        req.namespace.clone(),
                        tdl_core::TransferKind::Download,
                        0,
                        now_unix_ms(),
                    );
                    snap.state = TransferState::Completed;
                    snap
                };
                Ok(KnownDownloadOutcome::Finalized(FinalizedDownload {
                    result: KernelDownloadResult {
                        task_id: task.id,
                        destination: dest,
                        total_bytes: final_total,
                        resumed_bytes: final_resumed,
                        mtime,
                    },
                    final_progress,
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
        resumed_bytes: u64,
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

        let initial_chunks = task
            .bitmap
            .missing_aligned_chunks(self.config.app.part_size, self.config.align)?;
        let shared = Arc::new(DownloadSharedState::new(
            self,
            req,
            task,
            total_size,
            resumed_bytes,
            initial_chunks,
            cancel,
        ));
        if resumed_bytes > 0 {
            self.emit_progress_snapshot(&shared, resumed_bytes, true)
                .await;
        }

        let mut workers = JoinSet::new();
        let mut first_err: Option<EngineError> = None;
        let mut switch_location: Option<tdl_protocol::FileLocation> = None;

        loop {
            if let Some(loc) = shared.switch_to_stream.lock().await.take() {
                switch_location = Some(loc);
                break;
            }
            if cancel.is_cancelled() {
                first_err = Some(EngineError::Canceled);
                break;
            }

            let cur_dc = shared.endpoint.effective_dc().await;
            let desired = self
                .pool
                .adaptive()
                .target_workers(cur_dc, self.config.app.threads);
            let spawn_cap = if shared.probe_settled.load(Ordering::Acquire) {
                desired
            } else {
                desired.min(1)
            };

            while workers.len() < spawn_cap {
                let Some(spec) = shared.queue.lock().await.pop_front() else {
                    break;
                };
                let epoch_tok = {
                    let guard = shared.epoch_cancel.lock().await;
                    if guard.0 != spec.epoch {
                        continue;
                    }
                    guard.1.clone()
                };
                let kernel = self.clone();
                let s = Arc::clone(&shared);
                let w = Arc::clone(writer);
                let outer = cancel.clone();
                workers.spawn(async move {
                    kernel
                        .process_chunk_spec(s, w, spec, epoch_tok, outer)
                        .await
                });
            }

            if workers.is_empty() {
                if let Some(loc) = shared.switch_to_stream.lock().await.take() {
                    switch_location = Some(loc);
                    break;
                }
                let replan = {
                    let bm = shared.bitmap.lock().await;
                    if bm.is_complete() {
                        break;
                    }
                    bm.missing_aligned_chunks(self.config.app.part_size, self.config.align)?
                };
                if replan.is_empty() {
                    break;
                }
                let epoch = shared.reset_epoch.load(Ordering::Acquire);
                shared
                    .queue
                    .lock()
                    .await
                    .extend(replan.into_iter().map(|spec| QueuedChunk {
                        spec,
                        force_master: false,
                        epoch,
                    }));
                continue;
            }

            tokio::select! {
                Some(join_res) = workers.join_next() => {
                    match join_res {
                        Ok(Ok(())) => {
                            if let Some(loc) = shared.switch_to_stream.lock().await.take() {
                                switch_location = Some(loc);
                                break;
                            }
                        }
                        Ok(Err(werr)) => {
                            if !werr.err.is_canceled() && !cancel.is_cancelled() {
                                if let Some(loc) = shared.switch_to_stream.lock().await.take() {
                                    switch_location = Some(loc);
                                    break;
                                }
                                if werr
                                    .stale_fetch_epoch
                                    .is_some_and(|ep| shared.reset_epoch.load(Ordering::Acquire) != ep)
                                {
                                    continue;
                                }
                            }
                            first_err = Some(werr.err);
                            break;
                        }
                        Err(join_err) => {
                            first_err = Some(EngineError::Io(format!("chunk worker panicked: {join_err}")));
                            break;
                        }
                    }
                }
                () = cancel.cancelled() => {
                    first_err = Some(EngineError::Canceled);
                    break;
                }
            }
        }

        if let Some(location) = switch_location {
            workers.shutdown().await;
            task.bitmap = ChunkBitmap::new(0);
            task.media = Some(MediaDescriptor {
                size: None,
                location: location.clone(),
                ..shared.media.clone()
            });
            task.state = *shared.task_state.lock().await;
            self.clear_rate_limit_and_flush(task).await?;
            return Ok(KnownInnerOutcome::SwitchToStream {
                location,
                refreshes_used: shared.refresh_count.load(Ordering::Acquire),
            });
        }

        if let Some(err) = first_err {
            workers.shutdown().await;
            let _ = self.storage.flush().await;
            // Prefer the persisted bitmap so chunks committed during the final flush are
            // not dropped from the row if a worker was cut off mid-commit.
            task.bitmap = match self.storage.get_resume_bitmap(task.id).await {
                Ok(Some(bitmap)) => bitmap,
                _ => shared.bitmap.lock().await.clone(),
            };
            task.state = *shared.task_state.lock().await;
            // Publish the final committed bitmap before the failure transition so no
            // stale throttled counts can outlive the error.
            self.emit_progress_snapshot(&shared, task.bitmap.completed_bytes(), true)
                .await;
            return Err(err);
        }

        let final_total = shared.total_size.load(Ordering::Acquire);
        let final_resumed = shared.resumed_bytes.load(Ordering::Acquire);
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
        qchunk: QueuedChunk,
        epoch_cancel: CancelToken,
        outer_cancel: CancelToken,
    ) -> Result<(), WorkerError> {
        let spec = qchunk.spec;
        let force_master = qchunk.force_master;
        let initial_reset_epoch = qchunk.epoch;
        shared.active_workers.fetch_add(1, Ordering::AcqRel);
        let _guard = ActiveWorkerGuard(&shared.active_workers);

        let policy = ChunkRetryPolicy {
            takeout_id: shared.takeout_id,
            max_retries: shared.max_chunk_retries,
            max_flood_retries: shared.max_chunk_retries.max(3),
            overwrite_cdn: false,
            notify_migrate: true,
            probe_settled: Some(&shared.probe_settled),
        };
        let mut flood_handler = FloodHandler::Kernel {
            kernel: self,
            task_id: shared.task_id,
            target: FloodStateTarget::Shared(&shared.task_state),
        };
        let mut counters = ChunkRetryCounters::default();
        let req = ChunkRequest {
            offset: spec.offset,
            limit: spec.limit,
            precise: spec.precise,
            force_master,
        };

        loop {
            if shared.reset_epoch.load(Ordering::Acquire) != initial_reset_epoch {
                return Ok(());
            }
            let attempt = match fetch_chunk_resilient(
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
                Ok(attempt) => attempt,
                Err(err @ (EngineError::Storage(_) | EngineError::Io(_))) => {
                    return Err(err.into());
                }
                Err(err) => {
                    if !outer_cancel.is_cancelled()
                        && shared.reset_epoch.load(Ordering::Acquire) != initial_reset_epoch
                    {
                        return Ok(());
                    }
                    let stale_fetch_epoch = (!err.is_canceled()).then_some(initial_reset_epoch);
                    return Err(WorkerError {
                        err,
                        stale_fetch_epoch,
                    });
                }
            };
            match attempt {
                FetchAttempt::Chunk { chunk, .. } => {
                    return self
                        .commit_known_chunk(&shared, &writer, qchunk, chunk)
                        .await
                        .map_err(WorkerError::from);
                }
                FetchAttempt::FileMigrated => {
                    // Serializes with a file reference refresh persisting its own location.
                    let _bm = shared.bitmap.lock().await;
                    if shared.reset_epoch.load(Ordering::Acquire) != initial_reset_epoch {
                        return Ok(());
                    }
                    self.persist_download_media(&shared).await?;
                }
                FetchAttempt::FileReferenceExpired { attempt_epoch } => {
                    if shared.reset_epoch.load(Ordering::Acquire) != initial_reset_epoch {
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
                        if err.is_canceled()
                            && !outer_cancel.is_cancelled()
                            && shared.reset_epoch.load(Ordering::Acquire) != initial_reset_epoch
                        {
                            return Ok(());
                        }
                        return Err(err.into());
                    }
                }
            }
        }
    }

    async fn commit_known_chunk(
        &self,
        shared: &DownloadSharedState,
        writer: &BoundedDiskWriter,
        qchunk: QueuedChunk,
        chunk: DownloadChunk,
    ) -> Result<(), EngineError> {
        let spec = qchunk.spec;
        {
            let _size_guard = shared.size_epoch_lock.read().await;
            if shared.reset_epoch.load(Ordering::Acquire) != qchunk.epoch {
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
            let crc_opt = writer
                .write_chunk(spec.offset, Bytes::from(payload))
                .await?;
            self.storage
                .mark_chunk_done(
                    shared.task_id,
                    total_size,
                    spec.offset,
                    written_len,
                    crc_opt,
                    now_unix_ms(),
                )
                .await?;
            if crc_opt.is_some() && !shared.header_flushed.swap(true, Ordering::AcqRel) {
                self.storage.flush().await?;
            }

            let covered_end = spec.offset.saturating_add(written_len);
            if covered_end < spec_end {
                let need_master_fallback =
                    !covered_end.is_multiple_of(shared.align.bytes()) || covered_end <= spec.offset;
                if need_master_fallback && qchunk.force_master {
                    return Err(EngineError::Integrity(format!(
                        "master DC returned short chunk at offset {} (covered_end={covered_end}, spec_end={spec_end})",
                        spec.offset
                    )));
                }
                let rem_specs = plan_gap_in_file(
                    covered_end,
                    spec_end,
                    total_size,
                    shared.part_size,
                    shared.align,
                )?;
                if !rem_specs.is_empty() {
                    shared
                        .total_chunks
                        .fetch_add(rem_specs.len() as u64, Ordering::Relaxed);
                    let mut q = shared.queue.lock().await;
                    for s in rem_specs.into_iter().rev() {
                        q.push_front(QueuedChunk {
                            spec: s,
                            force_master: need_master_fallback,
                            epoch: qchunk.epoch,
                        });
                    }
                }
            }
            // Mark + count + emit under one bitmap guard so coalesced progress can never
            // publish an older committed byte total after a newer one within this epoch.
            let mut bm = shared.bitmap.lock().await;
            bm.mark_range_done(spec.offset, written_len);
            shared.chunks_done.fetch_add(1, Ordering::Relaxed);
            self.emit_progress_snapshot(shared, bm.completed_bytes(), false)
                .await;
        }
        Ok(())
    }
}
