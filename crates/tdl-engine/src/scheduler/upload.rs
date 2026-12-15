use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};
use tdl_core::{
    ChunkBitmap, Namespace, TransferId, TransferKind, TransferState, TransferTask,
    validate_upload_part,
};
use tdl_protocol::{
    MAX_UPLOAD_PART_SIZE, ProtocolError, UploadedFileDescriptor, should_use_big_file,
};
use tdl_storage::{TaskClaimPrecondition, TaskClaimSpec};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use super::download_common::{
    FloodHandler, FloodStateTarget, ProgressParams, backoff_transient_disconnect,
    extract_flood_wait,
};
use super::resume::now_unix_ms;
use super::{
    ActiveWorkerGuard, ClaimRequest, KernelUploadRequest, TransferKernel, UploadedFileHandle,
    validate_existing_for_start,
};
use crate::CancelToken;
use crate::disk::{open_regular_file, read_part_at_file, stream_md5_hex};
use crate::engine::{ClaimTracker, TaskControl};
use crate::error::EngineError;

/// The `app_metadata` key of an upload's [`UploadResumeState`].
fn upload_state_key(id: TransferId) -> String {
    format!("upload_state:{id}")
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct UploadResumeState {
    file_id: i64,
    part_size: i32,
    // Old records without a content digest cannot safely reuse remote parts.
    parts_sha256: [u8; 32],
    #[serde(default)]
    mtime_secs: Option<i64>,
    #[serde(default)]
    mtime_subsec_nanos: Option<u32>,
}

struct UploadSharedState {
    task_id: TransferId,
    namespace: Namespace,
    source_path: PathBuf,
    source_file: Arc<std::fs::File>,
    file_id: i64,
    total_parts: i32,
    is_big: bool,
    total_size: u64,
    /// Bytes sent so far, including `resumed_bytes`; parts never overlap.
    bytes_done: AtomicU64,
    chunks_done: AtomicU64,
    total_chunks: u64,
    active_workers: AtomicU64,
    started_at: Instant,
    /// Bytes already present in the bitmap when this upload started; excluded from the
    /// reported rate so resumed uploads do not inflate it.
    resumed_bytes: u64,
    task_state: Mutex<TransferState>,
    max_chunk_retries: u32,
    checks: UploadChecks,
}

struct OpenedUploadSource {
    source_file: Arc<std::fs::File>,
    source_modified: Option<std::time::SystemTime>,
    mtime: (Option<i64>, Option<u32>),
    total_size: u64,
}

struct UploadPlan {
    is_big: bool,
    file_id: i64,
    part_size: i32,
    total_parts: i32,
    total_parts_u64: u64,
}

impl UploadPlan {
    fn pending_parts(&self, bitmap: &ChunkBitmap, total_size: u64) -> VecDeque<(i32, u64, usize)> {
        (0..self.total_parts)
            .filter_map(|idx| {
                let off = (idx as u64) * (self.part_size as u64);
                let len = ((total_size - off).min(self.part_size as u64)) as usize;
                (!bitmap.contains_range(off, len as u64)).then_some((idx, off, len))
            })
            .collect()
    }
    fn into_handle(
        self,
        req: KernelUploadRequest,
        task_id: TransferId,
        md5_checksum: String,
        total_size: u64,
    ) -> UploadedFileHandle {
        UploadedFileHandle {
            task_id,
            descriptor: UploadedFileDescriptor {
                file_id: self.file_id,
                parts: self.total_parts,
                name: req.upload_name,
                md5_checksum,
                is_big: self.is_big,
                mime_type: req.mime_type,
                is_photo: req.is_photo,
                caption: req.caption,
                caption_entities: Vec::new(),
                thumb: None,
                video_meta: None,
                audio_meta: None,
                force_file: false,
            },
            total_bytes: total_size,
        }
    }
}

impl UploadSharedState {
    fn new(
        task: &TransferTask,
        req: &KernelUploadRequest,
        source_file: Arc<std::fs::File>,
        plan: &UploadPlan,
        checks: UploadChecks,
        pending: usize,
        max_chunk_retries: u32,
    ) -> Self {
        let completed_chunks = plan.total_parts_u64.saturating_sub(pending as u64);
        Self {
            task_id: task.id,
            namespace: req.namespace.clone(),
            source_path: req.source_path.clone(),
            source_file,
            file_id: plan.file_id,
            total_parts: plan.total_parts,
            is_big: plan.is_big,
            total_size: checks.size,
            bytes_done: AtomicU64::new(task.bitmap.completed_bytes()),
            chunks_done: AtomicU64::new(completed_chunks),
            total_chunks: plan.total_parts_u64,
            active_workers: AtomicU64::new(0),
            started_at: Instant::now(),
            resumed_bytes: task.bitmap.completed_bytes(),
            task_state: Mutex::new(task.state),
            max_chunk_retries,
            checks,
        }
    }
}

/// Per-part digests computed during the preflight read; each wire payload is verified
/// against the matching hash before every send so a replaced source can never ship bytes
/// that were never inspected.
#[derive(Debug, Clone)]
pub(crate) struct UploadChecks {
    pub size: u64,
    pub part_size: i32,
    pub hashes: Vec<[u8; 32]>,
}

impl UploadChecks {
    /// Bind the resume state to the ordered, fixed-width digests of all wire parts.
    /// Service uploads already computed them while inspecting the source.
    fn parts_digest(&self) -> [u8; 32] {
        Sha256::digest(self.hashes.as_flattened()).into()
    }

    /// Kernel callers may supply only a path. Validate their opened file in
    /// bounded parallel ranges without buffering the whole upload.
    async fn inspect(
        file: &Arc<std::fs::File>,
        path: &Path,
        size: u64,
        part_size: i32,
        threads: usize,
        cancel: &CancelToken,
    ) -> Result<Self, EngineError> {
        validate_upload_part(part_size, false)?;
        let count = i32::try_from(size.div_ceil(part_size as u64))
            .map_err(|_| EngineError::InvalidInput("upload exceeds maximum part count".into()))?
            as usize;
        let width = count.div_ceil(threads.max(1)).max(1);
        let mut workers = JoinSet::new();
        for start in (0..count).step_by(width) {
            let file = Arc::clone(file);
            let path = path.to_owned();
            let cancel = cancel.clone();
            workers.spawn(async move {
                let mut hashes = Vec::new();
                for index in start..(start + width).min(count) {
                    if cancel.is_cancelled() {
                        return Err(EngineError::Canceled);
                    }
                    let offset = index as u64 * part_size as u64;
                    let len = (size - offset).min(part_size as u64) as usize;
                    let part =
                        read_part_at_file(Arc::clone(&file), path.clone(), offset, len).await?;
                    hashes.push(<[u8; 32]>::from(Sha256::digest(part)));
                }
                Ok((start, hashes))
            });
        }
        let mut ranges = Vec::new();
        while let Some(result) = workers.join_next().await {
            ranges
                .push(result.map_err(|e| {
                    EngineError::Io(format!("inspect upload source failed: {e}"))
                })??);
        }
        ranges.sort_unstable_by_key(|(start, _)| *start);
        Ok(Self {
            size,
            part_size,
            hashes: ranges.into_iter().flat_map(|(_, hashes)| hashes).collect(),
        })
    }
}

pub(crate) fn select_upload_part_size(configured: i32, total_size: u64) -> i32 {
    const TELEGRAM_MAX_UPLOAD_PARTS: u64 = 4000;
    let mut part_size = configured.clamp(1024, MAX_UPLOAD_PART_SIZE);
    if validate_upload_part(part_size, false).is_err() {
        part_size = MAX_UPLOAD_PART_SIZE;
    }
    while total_size.div_ceil(part_size as u64) > TELEGRAM_MAX_UPLOAD_PARTS
        && part_size < MAX_UPLOAD_PART_SIZE
    {
        part_size = (part_size * 2).min(MAX_UPLOAD_PART_SIZE);
    }
    part_size
}

impl TransferKernel {
    async fn load_upload_resume_state(
        &self,
        existing: Option<&TransferTask>,
        meta_key: &str,
        req: &KernelUploadRequest,
        checks: &UploadChecks,
        mtime: (Option<i64>, Option<u32>),
    ) -> Result<Option<UploadResumeState>, EngineError> {
        let Some(task) = existing else {
            return Ok(None);
        };
        if task.state.is_terminal() {
            return Err(EngineError::InvalidState(task.id, task.state));
        }
        Ok(self
            .storage
            .get_app_metadata(meta_key)
            .await?
            .and_then(|raw| serde_json::from_str::<UploadResumeState>(&raw).ok())
            .filter(|state| {
                task.destination.as_deref() == Some(req.source_path.as_path())
                    && task.bitmap.total_size() == checks.size
                    && state.part_size == checks.part_size
                    && state.parts_sha256 == checks.parts_digest()
                    && state.mtime_secs.is_none_or(|m| Some(m) == mtime.0)
                    && state
                        .mtime_subsec_nanos
                        .is_none_or(|ns| Some(ns) == mtime.1)
                    && state.file_id > 0
                    && validate_upload_part(state.part_size, false).is_ok()
            }))
    }

    async fn open_upload_source(
        req: &KernelUploadRequest,
    ) -> Result<OpenedUploadSource, EngineError> {
        let src_path = req.source_path.clone();
        let (source_file, meta) = tokio::task::spawn_blocking(move || {
            let file = Arc::new(open_regular_file(&src_path, "upload source")?);
            let meta = file
                .metadata()
                .map_err(|e| EngineError::from_io_with_path(src_path.display().to_string(), e))?;
            Ok::<_, EngineError>((file, meta))
        })
        .await
        .map_err(|e| EngineError::Io(format!("open upload file task failed: {e}")))??;
        let total_size = meta.len();
        if total_size == 0 {
            return Err(EngineError::InvalidInput(
                "cannot upload empty 0-byte file".to_string(),
            ));
        }
        let source_modified = meta.modified().ok();
        let src_mtime = source_modified.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        let mtime = (
            src_mtime.map(|d| d.as_secs() as i64),
            src_mtime.map(|d| d.subsec_nanos()),
        );
        Ok(OpenedUploadSource {
            source_file,
            source_modified,
            mtime,
            total_size,
        })
    }

    async fn prepare_upload_claim(
        &self,
        req: &KernelUploadRequest,
        initial_id: TransferId,
        checks: &UploadChecks,
        mtime: (Option<i64>, Option<u32>),
    ) -> Result<(TaskClaimSpec, UploadPlan), EngineError> {
        let now_ms = now_unix_ms();
        let total_size = checks.size;
        let meta_key = upload_state_key(initial_id);

        let existing = self.storage.get_task(initial_id).await?;
        validate_existing_for_start(
            existing.as_ref(),
            TransferKind::Upload,
            &req.namespace,
            req.restart,
        )?;
        let existing = existing.filter(|_| !req.restart);
        let precondition = if req.restart {
            TaskClaimPrecondition::Any
        } else {
            match existing.as_ref() {
                Some(row) => TaskClaimPrecondition::Matches {
                    state: row.state,
                    attempt: row.attempt,
                    updated_at_ms: row.updated_at_ms,
                },
                None => TaskClaimPrecondition::Absent,
            }
        };
        let saved = self
            .load_upload_resume_state(existing.as_ref(), &meta_key, req, checks, mtime)
            .await?;

        let mut task = existing.unwrap_or_else(|| {
            let mut task = TransferTask::new(
                req.namespace.clone(),
                TransferKind::Upload,
                total_size,
                now_ms,
            );
            task.id = initial_id;
            task
        });
        let (state, metadata_update) = match saved {
            Some(state) => (state, None),
            None => {
                let state = UploadResumeState {
                    // The v4 version nibble keeps the low 63 bits of the LE value nonzero.
                    file_id: TransferId::new().as_uuid().to_u128_le() as i64 & i64::MAX,
                    part_size: checks.part_size,
                    parts_sha256: checks.parts_digest(),
                    mtime_secs: mtime.0,
                    mtime_subsec_nanos: mtime.1,
                };
                let json =
                    serde_json::to_string(&state).map_err(|e| EngineError::Io(e.to_string()))?;
                task.bitmap = ChunkBitmap::new(total_size);
                task.destination = Some(req.source_path.clone());
                task.updated_at_ms = now_ms;
                // Persisted atomically with `tasks` + `chunk_bitmaps` in `claim_task_running`
                // so a crash or concurrent process cannot pair stale `upload_state` with a new bitmap.
                (state, Some((meta_key, Some(json))))
            }
        };

        let total_parts_u64 = total_size.div_ceil(state.part_size as u64);
        let total_parts = i32::try_from(total_parts_u64)
            .map_err(|_| EngineError::InvalidInput("upload exceeds maximum part count".into()))?;

        Ok((
            TaskClaimSpec {
                task,
                restart: req.restart,
                precondition,
                part_header_crc32: None,
                metadata_update,
                now_ms,
            },
            UploadPlan {
                is_big: should_use_big_file(total_size),
                file_id: state.file_id,
                part_size: state.part_size,
                total_parts,
                total_parts_u64,
            },
        ))
    }

    async fn finalize_upload_task(
        &self,
        task: &mut TransferTask,
        shared: &UploadSharedState,
        source_modified: Option<std::time::SystemTime>,
        home_dc: i32,
        claim_tracker: &ClaimTracker,
    ) -> Result<String, EngineError> {
        let source_file = Arc::clone(&shared.source_file);
        let source_path = shared.source_path.clone();
        let total_size = shared.total_size;
        let checksum = if shared.is_big {
            String::new()
        } else {
            stream_md5_hex(Arc::clone(&source_file), source_path.clone(), total_size).await?
        };
        let checksum = tokio::task::spawn_blocking(move || {
            let current = source_file.metadata().map_err(|e| {
                EngineError::from_io_with_path(source_path.display().to_string(), e)
            })?;
            if current.len() != total_size || current.modified().ok() != source_modified {
                return Err(EngineError::Integrity(format!(
                    "upload source '{}' changed during upload",
                    source_path.display()
                )));
            }
            Ok(checksum)
        })
        .await
        .map_err(|e| EngineError::Io(format!("inspect upload file task failed: {e}")))??;

        self.clear_rate_limit_and_flush(task).await?;
        self.persist_transition(
            task.id,
            TransferState::Running,
            &[],
            TransferState::Completed,
            None,
            None,
        )
        .await?;
        claim_tracker.mark_settled(TransferState::Completed);
        self.emit_progress(ProgressParams {
            task_id: shared.task_id,
            namespace: &shared.namespace,
            kind: TransferKind::Upload,
            state: TransferState::Completed,
            bytes_done: total_size,
            resumed_bytes: shared.resumed_bytes,
            total_bytes: total_size,
            chunks_done: shared.total_chunks,
            total_chunks: shared.total_chunks.max(1),
            started_at: shared.started_at,
            active_workers: 0,
            target_workers: self
                .pool
                .adaptive()
                .target_workers(home_dc, self.config.app.threads),
            force: true,
        });
        Ok(checksum)
    }

    async fn run_upload_workers(
        &self,
        shared: &Arc<UploadSharedState>,
        home_dc: i32,
        mut pending_parts: VecDeque<(i32, u64, usize)>,
        cancel: &CancelToken,
    ) -> Option<EngineError> {
        let mut workers = JoinSet::new();
        let mut first_err = None;
        loop {
            if cancel.is_cancelled() {
                first_err = Some(EngineError::Canceled);
                break;
            }
            let desired = self
                .pool
                .adaptive()
                .target_workers(home_dc, self.config.app.threads);
            while workers.len() < desired {
                let Some((part_idx, off, len)) = pending_parts.pop_front() else {
                    break;
                };
                let kernel = self.clone();
                let us = Arc::clone(shared);
                let c = cancel.child_token();
                workers.spawn(async move {
                    kernel
                        .process_upload_part(us, home_dc, part_idx, off, len, c)
                        .await
                });
            }
            if workers.is_empty() {
                break;
            }
            tokio::select! {
                Some(res) = workers.join_next() => match res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => { first_err = Some(err); break; }
                    Err(join_err) => {
                        first_err = Some(EngineError::Io(format!("upload worker panicked: {join_err}")));
                        break;
                    }
                },
                () = cancel.cancelled() => { first_err = Some(EngineError::Canceled); break; }
            }
        }
        if first_err.is_some() {
            workers.shutdown().await;
            let _ = self.storage.flush().await;
            // A worker can commit a part and then be stopped while waiting
            // for a rate-limit transition to release the progress lock.
            self.emit_upload_progress(shared, home_dc, true).await;
        }
        first_err
    }

    /// Executes a streaming chunked upload (`upload.saveFilePart` / `saveBigFilePart`)
    /// without buffering the entire file in memory, persisting chunk progress in `StorageHandle`.
    pub(crate) async fn execute_upload(
        &self,
        req: KernelUploadRequest,
        checks: Option<UploadChecks>,
        ctrl: Arc<TaskControl>,
        claim_tracker: Arc<ClaimTracker>,
    ) -> Result<UploadedFileHandle, EngineError> {
        let cancel = &ctrl.cancel;
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let OpenedUploadSource {
            source_file,
            source_modified,
            mtime,
            total_size,
        } = Self::open_upload_source(&req).await?;
        let checks = self
            .source_checks(&req, &source_file, total_size, checks, cancel)
            .await?;
        let initial_id = req.task_id.unwrap_or_default();
        let (_slot, mut task, plan) = self
            .acquire_slot_and_claim(
                ClaimRequest {
                    initial_id,
                    kind: TransferKind::Upload,
                    namespace: &req.namespace,
                    restart: req.restart,
                    known_total: Some(total_size),
                    destination: Some(req.source_path.clone()),
                    pause_on_cancel: req.pause_on_cancel,
                },
                &ctrl,
                &claim_tracker,
                || self.prepare_upload_claim(&req, initial_id, &checks, mtime),
            )
            .await?;
        let task_id = task.id;

        let pending_parts = plan.pending_parts(&task.bitmap, total_size);
        let upload_shared = Arc::new(UploadSharedState::new(
            &task,
            &req,
            source_file,
            &plan,
            checks,
            pending_parts.len(),
            self.config.max_chunk_retries,
        ));

        let home_dc = self.pool.backend().home_dc();
        if upload_shared.resumed_bytes > 0 {
            self.emit_upload_progress(&upload_shared, home_dc, true)
                .await;
        }
        let first_err = self
            .run_upload_workers(&upload_shared, home_dc, pending_parts, cancel)
            .await;
        task.state = *upload_shared.task_state.lock().await;
        if let Some(err) = first_err {
            if err.is_canceled() {
                return self
                    .handle_transfer_cancel(
                        &mut task,
                        ctrl.effective_pause_on_cancel(req.pause_on_cancel),
                        &claim_tracker,
                    )
                    .await;
            }
            return Err(self
                .fail_task_and_emit(&mut task, err, &claim_tracker)
                .await);
        }

        let md5_checksum = match self
            .finalize_upload_task(
                &mut task,
                &upload_shared,
                source_modified,
                home_dc,
                &claim_tracker,
            )
            .await
        {
            Ok(checksum) => checksum,
            Err(err) => {
                return Err(self
                    .fail_task_and_emit(&mut task, err, &claim_tracker)
                    .await);
            }
        };

        Ok(plan.into_handle(req, task_id, md5_checksum, total_size))
    }

    async fn source_checks(
        &self,
        req: &KernelUploadRequest,
        source_file: &Arc<std::fs::File>,
        total_size: u64,
        checks: Option<UploadChecks>,
        cancel: &CancelToken,
    ) -> Result<UploadChecks, EngineError> {
        let part_size = select_upload_part_size(self.config.app.part_size, total_size);
        let checks = match checks {
            Some(c) if c.size == total_size && c.part_size == part_size => c,
            Some(_) => {
                return Err(EngineError::Integrity(
                    "upload input changed after inspection".into(),
                ));
            }
            None => {
                UploadChecks::inspect(
                    source_file,
                    &req.source_path,
                    total_size,
                    part_size,
                    self.config.app.threads,
                    cancel,
                )
                .await?
            }
        };

        Ok(checks)
    }

    async fn send_upload_part(
        &self,
        shared: &UploadSharedState,
        dc_id: i32,
        part_index: i32,
        payload: Vec<u8>,
        cancel: &CancelToken,
    ) -> Result<Result<Duration, ProtocolError>, EngineError> {
        let lease = match self
            .pool
            .acquire_media_lane_proto(dc_id, Some(shared.task_id), cancel)
            .await?
        {
            Ok(lease) => lease,
            Err(proto_err) => return Ok(Err(proto_err)),
        };
        let started = Instant::now();
        let send = async {
            if shared.is_big {
                self.pool
                    .media_pool()
                    .save_big_file_part(
                        &lease,
                        shared.file_id,
                        part_index,
                        shared.total_parts,
                        payload,
                    )
                    .await
            } else {
                self.pool
                    .media_pool()
                    .save_file_part(&lease, shared.file_id, part_index, payload)
                    .await
            }
        };
        tokio::select! {
            r = send => Ok(r.map(|()| started.elapsed())),
            () = cancel.cancelled() => Err(EngineError::Canceled),
        }
    }

    async fn record_upload_part_done(
        &self,
        shared: &UploadSharedState,
        dc_id: i32,
        offset: u64,
        len: usize,
        elapsed: Duration,
    ) -> Result<(), EngineError> {
        self.pool.adaptive().on_chunk_success(dc_id, elapsed);
        self.storage
            .mark_chunk_done(
                shared.task_id,
                shared.total_size,
                offset,
                len as u64,
                None,
                now_unix_ms(),
            )
            .await?;
        shared.bytes_done.fetch_add(len as u64, Ordering::Relaxed);
        shared.chunks_done.fetch_add(1, Ordering::Relaxed);
        self.emit_upload_progress(shared, dc_id, false).await;
        Ok(())
    }

    async fn emit_upload_progress(&self, shared: &UploadSharedState, dc_id: i32, force: bool) {
        let state_guard = shared.task_state.lock().await;
        self.emit_progress(ProgressParams {
            task_id: shared.task_id,
            namespace: &shared.namespace,
            kind: TransferKind::Upload,
            state: *state_guard,
            bytes_done: shared.bytes_done.load(Ordering::Acquire),
            resumed_bytes: shared.resumed_bytes,
            total_bytes: shared.total_size,
            chunks_done: shared.chunks_done.load(Ordering::Acquire),
            total_chunks: shared.total_chunks,
            started_at: shared.started_at,
            active_workers: shared.active_workers.load(Ordering::Acquire) as usize,
            target_workers: self
                .pool
                .adaptive()
                .target_workers(dc_id, self.config.app.threads),
            force,
        });
    }

    async fn process_upload_part(
        &self,
        shared: Arc<UploadSharedState>,
        dc_id: i32,
        part_index: i32,
        offset: u64,
        len: usize,
        cancel: CancelToken,
    ) -> Result<(), EngineError> {
        shared.active_workers.fetch_add(1, Ordering::AcqRel);
        let _guard = ActiveWorkerGuard(&shared.active_workers);

        let mut retries = 0u32;
        let mut flood_retries = 0u32;
        let max_flood_retries = shared.max_chunk_retries.max(3);

        loop {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let payload = read_part_at_file(
                Arc::clone(&shared.source_file),
                shared.source_path.clone(),
                offset,
                len,
            )
            .await?;
            if shared.checks.hashes.get(part_index as usize)
                != Some(&<[u8; 32]>::from(Sha256::digest(&payload)))
            {
                return Err(EngineError::Integrity(format!(
                    "upload source '{}' changed after inspection",
                    shared.source_path.display()
                )));
            }
            match self
                .send_upload_part(&shared, dc_id, part_index, payload, &cancel)
                .await?
            {
                Ok(elapsed) => {
                    return self
                        .record_upload_part_done(&shared, dc_id, offset, len, elapsed)
                        .await;
                }
                Err(ProtocolError::TransientDisconnect(msg)) => {
                    backoff_transient_disconnect(
                        &self.pool,
                        dc_id,
                        true,
                        &mut retries,
                        shared.max_chunk_retries,
                        || {
                            format!(
                                "upload part {part_index} failed after {} retries: {msg}",
                                shared.max_chunk_retries
                            )
                        },
                        &cancel,
                    )
                    .await?;
                }
                Err(err) => {
                    let Some(flood) = extract_flood_wait(&err, dc_id) else {
                        return Err(EngineError::from(err));
                    };
                    let mut flood_handler = FloodHandler::Kernel {
                        kernel: self,
                        task_id: shared.task_id,
                        target: FloodStateTarget::Shared(&shared.task_state),
                    };
                    flood_handler
                        .handle_flood(
                            &self.pool,
                            &mut flood_retries,
                            max_flood_retries,
                            flood,
                            &cancel,
                        )
                        .await?;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_part_size_respects_alignment_and_part_count() {
        assert_eq!(select_upload_part_size(65_536, 1_000_000), 65_536);
        assert_eq!(select_upload_part_size(65_536, 65_536 * 4001), 131_072);
        assert_eq!(
            select_upload_part_size(98_304, 1_000_000),
            MAX_UPLOAD_PART_SIZE
        );
        assert_eq!(
            select_upload_part_size(1025, 1_000_000),
            MAX_UPLOAD_PART_SIZE
        );
    }
}
