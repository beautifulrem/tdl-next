mod recovery;

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

use bytes::Bytes;
use tdl_core::{
    ChunkAlign, ChunkBitmap, ChunkSpec, Namespace, TransferId, TransferState, TransferTask,
};
use tdl_protocol::{CdnRedirectInfo, FileLocation, ProtocolError};
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinSet;

use super::download_common::{ChunkFetchParams, count_file_migrate, extract_flood_wait};
use super::resume::{now_unix_ms, plan_gap_chunks};
use super::{ActiveWorkerGuard, KernelDownloadRequest, KernelDownloadResult, TransferKernel};
use crate::cancel::CancelToken;
use crate::disk::{BoundedDiskWriter, StagingPaths};
use crate::error::EngineError;

#[derive(Debug, Clone, Copy)]
struct QueuedChunk {
    spec: ChunkSpec,
    force_master: bool,
}

/// Shared concurrent state for a multi-worker known-size download.
///
/// Lock acquisition order (strictly preserved to prevent deadlocks):
/// 1. `refresh_lock` -> `size_epoch_lock` -> `bitmap` -> `queue`
/// 2. `rate_limit_lock` -> `task_state` (always released before awaiting DC cooldowns)
struct DownloadSharedState {
    task_id: TransferId,
    namespace: Namespace,
    part_size: i32,
    align: ChunkAlign,
    total_size: AtomicU64,
    origin: tdl_core::OriginRef,
    location: RwLock<FileLocation>,
    cdn_redirect: RwLock<Option<CdnRedirectInfo>>,
    bitmap: Mutex<ChunkBitmap>,
    queue: Mutex<VecDeque<QueuedChunk>>,
    refresh_lock: Mutex<()>,
    size_epoch_lock: RwLock<()>,
    refresh_epoch: AtomicU64,
    refresh_count: AtomicU32,
    chunks_done: AtomicU64,
    total_chunks: AtomicU64,
    active_workers: AtomicU64,
    mtime: Mutex<Option<i32>>,
    rate_limit_lock: Mutex<()>,
    task_state: Mutex<TransferState>,
    started_at: Instant,
    resumed_bytes: u64,
    header_flushed: AtomicBool,
    probe_settled: AtomicBool,
    takeout_id: Option<tdl_core::TakeoutSessionId>,
    max_file_ref_refreshes: u32,
    max_chunk_retries: u32,
}

impl TransferKernel {
    pub(super) async fn run_known_size_download(
        &self,
        req: &KernelDownloadRequest,
        task: &mut TransferTask,
        paths: &StagingPaths,
        total_size: u64,
        cancel: &CancelToken,
    ) -> Result<KernelDownloadResult, EngineError> {
        let resumed_bytes = task.bitmap.completed_bytes();
        let has_resume = resumed_bytes > 0 && !req.restart;
        let writer = Arc::new(
            BoundedDiskWriter::open(paths.clone(), total_size, has_resume, &self.config.disk)
                .await?,
        );

        if total_size == 0 {
            let dest = Arc::try_unwrap(writer)
                .map_err(|_| EngineError::Io("disk writer still referenced".into()))?
                .finalize(req.overwrite, None, self.config.disk.fsync_on_finalize)
                .await?;
            self.storage.flush().await?;
            return Ok(KernelDownloadResult {
                task_id: task.id,
                destination: dest,
                total_bytes: 0,
                resumed_bytes: 0,
                mtime: None,
            });
        }

        let initial_chunks = task
            .bitmap
            .missing_aligned_chunks(self.config.app.part_size, self.config.align)?;
        let total_chunks = (initial_chunks.len() as u64).max(1);

        let shared = Arc::new(DownloadSharedState {
            task_id: task.id,
            namespace: req.namespace.clone(),
            part_size: self.config.app.part_size,
            align: self.config.align,
            total_size: AtomicU64::new(total_size),
            origin: req.media.origin.clone(),
            location: RwLock::new(req.media.location.clone()),
            cdn_redirect: RwLock::new(None),
            bitmap: Mutex::new(task.bitmap.clone()),
            queue: Mutex::new(
                initial_chunks
                    .into_iter()
                    .map(|spec| QueuedChunk {
                        spec,
                        force_master: false,
                    })
                    .collect(),
            ),
            refresh_lock: Mutex::new(()),
            size_epoch_lock: RwLock::new(()),
            refresh_epoch: AtomicU64::new(0),
            refresh_count: AtomicU32::new(0),
            chunks_done: AtomicU64::new(0),
            total_chunks: AtomicU64::new(total_chunks),
            active_workers: AtomicU64::new(0),
            mtime: Mutex::new(None),
            rate_limit_lock: Mutex::new(()),
            task_state: Mutex::new(task.state),
            started_at: Instant::now(),
            resumed_bytes,
            header_flushed: AtomicBool::new(false),
            probe_settled: AtomicBool::new(false),
            takeout_id: req.takeout.as_ref().map(|t| t.id()),
            max_file_ref_refreshes: self.config.max_file_ref_refreshes,
            max_chunk_retries: self.config.max_chunk_retries,
        });

        let mut workers = JoinSet::new();
        let mut first_err: Option<EngineError> = None;

        loop {
            if cancel.is_cancelled() {
                first_err = Some(EngineError::Canceled);
                break;
            }

            let master_dc = shared.location.read().await.dc_id();
            let cur_dc = shared
                .cdn_redirect
                .read()
                .await
                .as_ref()
                .map_or(master_dc, |r| r.dc_id);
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
                let next_spec = {
                    let mut q = shared.queue.lock().await;
                    q.pop_front()
                };
                let Some(spec) = next_spec else {
                    break;
                };
                let kernel = self.clone();
                let s = Arc::clone(&shared);
                let w = Arc::clone(&writer);
                let c = cancel.child_token();
                workers.spawn(async move { kernel.process_chunk_spec(s, w, spec, c).await });
            }

            if workers.is_empty() {
                let done = shared.bitmap.lock().await.is_complete();
                if done {
                    break;
                }
                let replan = {
                    let bm = shared.bitmap.lock().await;
                    bm.missing_aligned_chunks(self.config.app.part_size, self.config.align)?
                };
                if replan.is_empty() {
                    break;
                }
                shared
                    .queue
                    .lock()
                    .await
                    .extend(replan.into_iter().map(|spec| QueuedChunk {
                        spec,
                        force_master: false,
                    }));
                continue;
            }

            tokio::select! {
                Some(join_res) = workers.join_next() => {
                    match join_res {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            first_err = Some(err);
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

        if let Some(err) = first_err {
            workers.shutdown().await;
            let _ = writer.flush().await;
            if let Ok(raw_writer) = Arc::try_unwrap(writer) {
                raw_writer.close().await;
            }
            let _ = self.storage.flush().await;
            let final_bm = shared.bitmap.lock().await.clone();
            task.bitmap = final_bm;
            task.state = *shared.task_state.lock().await;
            return Err(err);
        }

        let final_total = shared.total_size.load(Ordering::Acquire);
        let final_bm = shared.bitmap.lock().await.clone();
        task.bitmap = final_bm;
        task.state = *shared.task_state.lock().await;
        let mtime = *shared.mtime.lock().await;

        if task.state == TransferState::WaitingRateLimit {
            let now = now_unix_ms();
            *task = self
                .storage
                .update_task_state(task.id, TransferState::Running, None, None, now)
                .await?;
        }

        self.storage.flush().await?;
        let raw_writer = Arc::try_unwrap(writer)
            .map_err(|_| EngineError::Io("disk writer still held after workers finished".into()))?;
        let dest = raw_writer
            .finalize(req.overwrite, mtime, self.config.disk.fsync_on_finalize)
            .await?;

        self.emit_progress_snapshot(&shared, final_total, TransferState::Completed, true)
            .await;

        Ok(KernelDownloadResult {
            task_id: task.id,
            destination: dest,
            total_bytes: final_total,
            resumed_bytes,
            mtime,
        })
    }

    async fn process_chunk_spec(
        &self,
        shared: Arc<DownloadSharedState>,
        writer: Arc<BoundedDiskWriter>,
        qchunk: QueuedChunk,
        cancel: CancelToken,
    ) -> Result<(), EngineError> {
        let spec = qchunk.spec;
        let force_master = qchunk.force_master;
        shared.active_workers.fetch_add(1, Ordering::AcqRel);
        let _guard = ActiveWorkerGuard(&shared.active_workers);

        let initial_total = shared.total_size.load(Ordering::Acquire);
        let max_flood_retries = shared.max_chunk_retries.max(3);
        let mut transient_retries = 0u32;
        let mut flood_retries = 0u32;
        let mut migrates = 0u32;
        loop {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            if shared.total_size.load(Ordering::Acquire) != initial_total {
                return Ok(());
            }

            let attempt_epoch = shared.refresh_epoch.load(Ordering::Acquire);
            let loc = shared.location.read().await.clone();
            let redirect_opt = shared.cdn_redirect.read().await.clone();
            let dc_id = loc.dc_id();
            let used_cdn = !force_master && redirect_opt.is_some();
            let effective_dc = if used_cdn {
                redirect_opt.as_ref().map_or(dc_id, |r| r.dc_id)
            } else {
                dc_id
            };

            let req_start = Instant::now();
            let fetch_res = self
                .fetch_download_chunk(
                    ChunkFetchParams {
                        task_id: shared.task_id,
                        location: &loc,
                        cdn_redirect: redirect_opt.as_ref(),
                        offset: spec.offset,
                        limit: spec.limit,
                        precise: spec.precise,
                        force_master,
                        takeout_id: shared.takeout_id,
                    },
                    &cancel,
                )
                .await?;

            match fetch_res {
                Ok(chunk) => {
                    shared.probe_settled.store(true, Ordering::Release);
                    let rtt = req_start.elapsed();
                    self.pool
                        .adaptive()
                        .on_chunk_success(effective_dc, rtt, chunk.bytes.len());

                    let bytes_done = {
                        let _size_guard = shared.size_epoch_lock.read().await;
                        let total_size = shared.total_size.load(Ordering::Acquire);
                        if total_size != initial_total {
                            return Ok(());
                        }

                        if chunk.mtime > 0 {
                            let mut mtime_guard = shared.mtime.lock().await;
                            if mtime_guard.is_none() {
                                *mtime_guard = Some(chunk.mtime);
                            }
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
                        let max_expected_len = (spec_end - spec.offset) as usize;
                        let mut payload = chunk.bytes;
                        if payload.len() > max_expected_len {
                            payload.truncate(max_expected_len);
                        }
                        if payload.is_empty() {
                            return Ok(());
                        }

                        let written_len = payload.len() as u64;
                        let write_offset = spec.offset;
                        let crc_opt = writer
                            .write_chunk(write_offset, Bytes::from(payload))
                            .await?;

                        let now_ms = now_unix_ms();
                        let bytes_done = {
                            let mut bm = shared.bitmap.lock().await;
                            bm.mark_range_done(write_offset, written_len)?;
                            bm.completed_bytes()
                        };
                        self.storage
                            .mark_chunk_done(
                                shared.task_id,
                                total_size,
                                write_offset,
                                written_len,
                                crc_opt,
                                now_ms,
                            )
                            .await?;
                        if crc_opt.is_some() && !shared.header_flushed.swap(true, Ordering::AcqRel)
                        {
                            self.storage.flush().await?;
                        }

                        let covered_end = write_offset.saturating_add(written_len);
                        if covered_end < spec_end {
                            let align_bytes = shared.align.bytes();
                            let need_master_fallback = !covered_end.is_multiple_of(align_bytes)
                                || covered_end <= spec.offset;
                            if need_master_fallback && force_master {
                                return Err(EngineError::Integrity(format!(
                                    "master DC returned short chunk at offset {} (covered_end={covered_end}, spec_end={spec_end})",
                                    spec.offset
                                )));
                            }
                            let rem_specs = plan_gap_chunks(
                                covered_end,
                                spec_end,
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
                                    });
                                }
                            }
                        }
                        bytes_done
                    };

                    shared.chunks_done.fetch_add(1, Ordering::Relaxed);
                    self.emit_progress_snapshot(&shared, bytes_done, TransferState::Running, false)
                        .await;
                    return Ok(());
                }
                Err(ProtocolError::CdnRedirect(redirect)) => {
                    {
                        let mut guard = shared.cdn_redirect.write().await;
                        if guard.is_none() {
                            *guard = Some(*redirect);
                        }
                    }
                    shared.probe_settled.store(true, Ordering::Release);
                    continue;
                }
                Err(ProtocolError::FileMigrate { dc_id: target_dc }) => {
                    count_file_migrate(&mut migrates, spec.offset)?;
                    let mut loc_guard = shared.location.write().await;
                    let updated = loc_guard.with_dc_id(target_dc);
                    *loc_guard = updated.clone();
                    drop(loc_guard);

                    let bm = shared.bitmap.lock().await;
                    if let Ok(Some(mut persisted)) = self.storage.get_task(shared.task_id).await {
                        if let Some(ref mut med) = persisted.media {
                            med.location = updated;
                        }
                        persisted.bitmap = bm.clone();
                        persisted.updated_at_ms = now_unix_ms();
                        let _ = self.storage.upsert_task(&persisted).await;
                    }
                    continue;
                }
                Err(ProtocolError::FileReferenceExpired) => {
                    self.refresh_file_ref_single_flight(&shared, &writer, attempt_epoch, &cancel)
                        .await?;
                    if shared.total_size.load(Ordering::Acquire) != initial_total {
                        return Ok(());
                    }
                    continue;
                }
                Err(ProtocolError::SlowmodeWait { seconds }) => {
                    self.handle_slowmode_wait(shared.task_id, effective_dc, seconds, &cancel)
                        .await?;
                    continue;
                }
                Err(ProtocolError::TransientDisconnect(msg)) => {
                    self.handle_transient_disconnect(
                        effective_dc,
                        &mut transient_retries,
                        shared.max_chunk_retries,
                        || {
                            format!(
                                "chunk at offset {} failed after {} retries: {msg}",
                                spec.offset, shared.max_chunk_retries
                            )
                        },
                        &cancel,
                    )
                    .await?;
                    continue;
                }
                Err(err) => {
                    if let Some((flood_dc, seconds, premium)) =
                        extract_flood_wait(&err, effective_dc)
                    {
                        self.record_and_check_flood_retry(
                            &mut flood_retries,
                            max_flood_retries,
                            flood_dc,
                            seconds,
                            premium,
                        )?;
                        self.handle_flood_wait(&shared, flood_dc, seconds, premium, &cancel)
                            .await?;
                        continue;
                    }
                    return Err(EngineError::from(err));
                }
            }
        }
    }
}
