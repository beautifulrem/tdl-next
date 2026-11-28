use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, OptionalExtension, params};
use tdl_core::{ChunkBitmap, Namespace, TransferId, TransferState, TransferTask};
use tdl_protocol::SnapshotUpdatesState;
use tokio::sync::{mpsc, oneshot};

use crate::error::StorageError;
use crate::fs_sec::enforce_db_sidecar_permissions;
use crate::models::{
    CachedPeerRecord, DcEndpointRecord, NamespaceRecord, RedactedConfigSummary,
    TransferHistoryEntry, i64_to_u64, peer_kind_to_str, transfer_kind_to_str,
    transfer_state_to_str, u64_to_i64,
};

pub(crate) type OverlayMap = Arc<RwLock<HashMap<TransferId, (usize, ChunkBitmap)>>>;

struct SeqGuard<'a>(&'a AtomicU64);

impl<'a> SeqGuard<'a> {
    fn begin(seq: &'a AtomicU64) -> Self {
        seq.fetch_add(1, Ordering::Release);
        Self(seq)
    }
}

impl Drop for SeqGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Release);
    }
}

#[derive(Debug, Default)]
pub(crate) struct AtomicMetrics {
    pub(crate) total_writes: AtomicU64,
    pub(crate) total_bitmap_flushes: AtomicU64,
    pub(crate) total_bitmap_batches: AtomicU64,
    pub(crate) wal_checkpoint_count: AtomicU64,
}

pub(crate) struct PreparedSessionMeta {
    pub(crate) app_kind: String,
    pub(crate) api_id: Option<i32>,
    pub(crate) home_dc: i32,
    pub(crate) user_id: Option<i64>,
    pub(crate) username: Option<String>,
    pub(crate) first_name: Option<String>,
    pub(crate) last_name: Option<String>,
    pub(crate) is_bot: bool,
    pub(crate) overwrite_profile_fields: bool,
    pub(crate) secret_ref: String,
    pub(crate) dc_endpoints: Vec<DcEndpointRecord>,
    pub(crate) updates_state: SnapshotUpdatesState,
}

pub(crate) struct PreparedNamespaceImport {
    pub(crate) namespace: Namespace,
    pub(crate) app_kind: String,
    pub(crate) api_id: Option<i32>,
    pub(crate) home_dc: i32,
    pub(crate) user_id: Option<i64>,
    pub(crate) username: Option<String>,
    pub(crate) first_name: Option<String>,
    pub(crate) last_name: Option<String>,
    pub(crate) is_bot: bool,
    pub(crate) session: Option<PreparedSessionMeta>,
    pub(crate) dc_endpoints: Vec<DcEndpointRecord>,
    pub(crate) peers: Vec<CachedPeerRecord>,
    pub(crate) updates_state: Option<SnapshotUpdatesState>,
}

pub(crate) enum WriteCommand {
    EnsureNamespace {
        namespace: Namespace,
        app_kind: String,
        api_id: Option<i32>,
        home_dc: i32,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    UpsertNamespaceProfile {
        record: NamespaceRecord,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    DeleteNamespace {
        namespace: Namespace,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    UpsertTask {
        task: Box<TransferTask>,
        part_header_crc32: Option<u32>,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    UpdateTaskState {
        id: TransferId,
        next: TransferState,
        last_error: Option<String>,
        clear_error: bool,
        rate_limit_until_ms: Option<i64>,
        now_ms: i64,
        reply: oneshot::Sender<Result<TransferTask, StorageError>>,
    },
    DeleteTask {
        id: TransferId,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    MarkChunkDone {
        task_id: TransferId,
        total_size: u64,
        offset: u64,
        len: u64,
        part_header_crc32: Option<u32>,
        now_ms: i64,
    },
    ResetBitmap {
        task_id: TransferId,
        total_size: u64,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    RecordHistory {
        entry: TransferHistoryEntry,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    UpsertPeers {
        namespace: Namespace,
        peers: Vec<CachedPeerRecord>,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    SaveDcEndpoints {
        namespace: Namespace,
        endpoints: Vec<DcEndpointRecord>,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    SaveUpdatesState {
        namespace: Namespace,
        state: SnapshotUpdatesState,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    SaveConfigAudit {
        namespace: Namespace,
        summary: RedactedConfigSummary,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    SaveAppMetadata {
        key: String,
        value_json: String,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    SaveSessionSplit {
        namespace: Namespace,
        session: PreparedSessionMeta,
        peers: Vec<CachedPeerRecord>,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    ImportPrepared {
        items: Vec<PreparedNamespaceImport>,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    Flush {
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    CheckpointTruncate {
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    Shutdown {
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
}

struct PendingBitmap {
    bitmap: ChunkBitmap,
    part_header_crc32: Option<u32>,
    updated_at_ms: i64,
    ops: usize,
}

pub(crate) struct WriterConfig {
    pub(crate) db_path: PathBuf,
    pub(crate) flush_interval: Duration,
    pub(crate) flush_batch_size: usize,
    pub(crate) overlay: OverlayMap,
    pub(crate) flush_seq: Arc<AtomicU64>,
    pub(crate) metrics: Arc<AtomicMetrics>,
}

pub(crate) fn run_writer_actor(
    rt: tokio::runtime::Handle,
    mut conn: Connection,
    mut rx: mpsc::Receiver<WriteCommand>,
    cfg: WriterConfig,
) {
    let mut pending: HashMap<TransferId, PendingBitmap> = HashMap::new();
    let mut pending_ops: usize = 0;
    let mut flush_deadline = Instant::now() + cfg.flush_interval;
    let mut consecutive_flush_errors: u32 = 0;
    let mut sidecar_ready = false;

    loop {
        let next_cmd = if pending.is_empty() {
            match rt.block_on(rx.recv()) {
                Some(cmd) => Some(cmd),
                None => break,
            }
        } else {
            let now = Instant::now();
            if now >= flush_deadline {
                run_background_flush(
                    &mut conn,
                    &mut pending,
                    &mut pending_ops,
                    &cfg,
                    &mut sidecar_ready,
                    &mut flush_deadline,
                    &mut consecutive_flush_errors,
                );
                continue;
            }
            let remaining = flush_deadline - now;
            match rt.block_on(tokio::time::timeout(remaining, rx.recv())) {
                Ok(Some(cmd)) => Some(cmd),
                Ok(None) => {
                    let _ = flush_pending_bitmaps(
                        &mut conn,
                        &mut pending,
                        &mut pending_ops,
                        &cfg,
                        &mut sidecar_ready,
                    );
                    break;
                }
                Err(_) => {
                    run_background_flush(
                        &mut conn,
                        &mut pending,
                        &mut pending_ops,
                        &cfg,
                        &mut sidecar_ready,
                        &mut flush_deadline,
                        &mut consecutive_flush_errors,
                    );
                    continue;
                }
            }
        };

        let Some(cmd) = next_cmd else {
            break;
        };

        match cmd {
            WriteCommand::MarkChunkDone {
                task_id,
                total_size,
                offset,
                len,
                part_header_crc32,
                now_ms,
            } => {
                if pending.is_empty() {
                    flush_deadline = Instant::now() + cfg.flush_interval;
                }
                let upd = ChunkDoneUpdate {
                    task_id,
                    total_size,
                    offset,
                    len,
                    part_header_crc32,
                    now_ms,
                };
                match stage_chunk_done(&conn, &mut pending, &cfg.overlay, upd) {
                    Ok(true) => {
                        pending_ops += 1;
                        if pending_ops >= cfg.flush_batch_size {
                            run_background_flush(
                                &mut conn,
                                &mut pending,
                                &mut pending_ops,
                                &cfg,
                                &mut sidecar_ready,
                                &mut flush_deadline,
                                &mut consecutive_flush_errors,
                            );
                        }
                    }
                    Ok(false) => {
                        // Missing or deleted task: cleanly dropped without poisoning pending.
                    }
                    Err(e) => {
                        decrement_or_remove_overlay(&cfg.overlay, task_id, 1);
                        tracing::error!(%task_id, error = %e, "failed staging chunk bitmap update");
                    }
                }
            }
            other => {
                if !pending.is_empty() {
                    match flush_pending_bitmaps(
                        &mut conn,
                        &mut pending,
                        &mut pending_ops,
                        &cfg,
                        &mut sidecar_ready,
                    ) {
                        Ok(()) => {
                            consecutive_flush_errors = 0;
                            flush_deadline = Instant::now() + cfg.flush_interval;
                        }
                        Err(e) => {
                            consecutive_flush_errors = consecutive_flush_errors.saturating_add(1);
                            let backoff =
                                next_flush_backoff(cfg.flush_interval, consecutive_flush_errors);
                            flush_deadline = Instant::now() + backoff;
                            reply_flush_error(other, e);
                            continue;
                        }
                    }
                }

                match other {
                    WriteCommand::Shutdown { reply } => {
                        let res = checkpoint_truncate_impl(&conn, &cfg, &mut sidecar_ready);
                        let _ = reply.send(res);
                        return;
                    }
                    cmd => handle_immediate_command(&mut conn, cmd, &cfg, &mut sidecar_ready),
                }
            }
        }
    }

    let _ = checkpoint_truncate_impl(&conn, &cfg, &mut sidecar_ready);
}

fn next_flush_backoff(base: Duration, consecutive_errors: u32) -> Duration {
    let floor = base.max(Duration::from_millis(10));
    let shift = consecutive_errors.saturating_sub(1).min(6);
    floor
        .saturating_mul(1u32 << shift)
        .min(Duration::from_secs(2))
}

fn run_background_flush(
    conn: &mut Connection,
    pending: &mut HashMap<TransferId, PendingBitmap>,
    pending_ops: &mut usize,
    cfg: &WriterConfig,
    sidecar_ready: &mut bool,
    flush_deadline: &mut Instant,
    consecutive_flush_errors: &mut u32,
) {
    match flush_pending_bitmaps(conn, pending, pending_ops, cfg, sidecar_ready) {
        Ok(()) => {
            *consecutive_flush_errors = 0;
            *flush_deadline = Instant::now() + cfg.flush_interval;
        }
        Err(err) => {
            *consecutive_flush_errors = consecutive_flush_errors.saturating_add(1);
            let backoff = next_flush_backoff(cfg.flush_interval, *consecutive_flush_errors);
            *flush_deadline = Instant::now() + backoff;
            tracing::warn!(
                consecutive_errors = *consecutive_flush_errors,
                backoff_ms = backoff.as_millis() as u64,
                error = %err,
                "deferred chunk bitmap flush failed; backing off before retry"
            );
        }
    }
}

struct ChunkDoneUpdate {
    task_id: TransferId,
    total_size: u64,
    offset: u64,
    len: u64,
    part_header_crc32: Option<u32>,
    now_ms: i64,
}

fn decrement_or_remove_overlay(overlay: &OverlayMap, task_id: TransferId, ops: usize) {
    let mut guard = overlay.write().unwrap_or_else(|p| p.into_inner());
    if let Some(slot) = guard.get_mut(&task_id) {
        if slot.0 <= ops {
            guard.remove(&task_id);
        } else {
            slot.0 -= ops;
        }
    }
}

fn stage_chunk_done(
    conn: &Connection,
    pending: &mut HashMap<TransferId, PendingBitmap>,
    overlay: &OverlayMap,
    upd: ChunkDoneUpdate,
) -> Result<bool, StorageError> {
    if let Some(entry) = pending.get_mut(&upd.task_id) {
        entry.bitmap.mark_range_done(upd.offset, upd.len)?;
        if let Some(crc) = upd.part_header_crc32 {
            entry.part_header_crc32 = Some(crc);
        }
        entry.updated_at_ms = upd.now_ms;
        entry.ops += 1;
        return Ok(true);
    }

    let task_exists = {
        let mut stmt = conn.prepare_cached("SELECT 1 FROM tasks WHERE id = ?1;")?;
        stmt.query_row(params![upd.task_id.to_string()], |_| Ok(()))
            .optional()?
            .is_some()
    };
    if !task_exists {
        tracing::warn!(task_id = %upd.task_id, "dropping chunk bitmap update for missing or deleted task");
        decrement_or_remove_overlay(overlay, upd.task_id, 1);
        return Ok(false);
    }

    let existing = load_bitmap_row(conn, upd.task_id)?;
    let (mut bitmap, mut existing_crc) = match existing {
        Some((bm, crc)) if bm.total_size() == upd.total_size => (bm, crc),
        _ => (ChunkBitmap::new(upd.total_size), None),
    };
    bitmap.mark_range_done(upd.offset, upd.len)?;
    if let Some(crc) = upd.part_header_crc32 {
        existing_crc = Some(crc);
    }

    pending.insert(
        upd.task_id,
        PendingBitmap {
            bitmap,
            part_header_crc32: existing_crc,
            updated_at_ms: upd.now_ms,
            ops: 1,
        },
    );
    Ok(true)
}

fn maybe_enforce_sidecar_permissions(
    db_path: &Path,
    sidecar_ready: &mut bool,
) -> Result<(), StorageError> {
    if *sidecar_ready {
        return Ok(());
    }
    enforce_db_sidecar_permissions(db_path)?;
    let wal_path = crate::fs_sec::sidecar_path(db_path, "-wal");
    let shm_path = crate::fs_sec::sidecar_path(db_path, "-shm");
    if wal_path.exists() && shm_path.exists() {
        *sidecar_ready = true;
    }
    Ok(())
}

fn flush_pending_bitmaps(
    conn: &mut Connection,
    pending: &mut HashMap<TransferId, PendingBitmap>,
    pending_ops: &mut usize,
    cfg: &WriterConfig,
    sidecar_ready: &mut bool,
) -> Result<(), StorageError> {
    if pending.is_empty() {
        *pending_ops = 0;
        return Ok(());
    }

    let mut tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut flushed_counts: Vec<(TransferId, usize)> = Vec::with_capacity(pending.len());
    let mut dropped_counts: Vec<(TransferId, usize)> = Vec::new();
    let mut existing_entries: Vec<(TransferId, &PendingBitmap)> = Vec::with_capacity(pending.len());
    {
        let mut check_stmt = tx.prepare_cached("SELECT 1 FROM tasks WHERE id = ?1;")?;
        for (task_id, entry) in pending.iter() {
            let task_id_str = task_id.to_string();
            let exists = check_stmt
                .query_row(params![&task_id_str], |_| Ok(()))
                .optional()?
                .is_some();
            if !exists {
                tracing::warn!(%task_id, "dropping pending chunk bitmap for deleted/missing task");
                dropped_counts.push((*task_id, entry.ops));
            } else {
                existing_entries.push((*task_id, entry));
            }
        }
    }

    let single_entry = existing_entries.len() == 1;
    let upsert_sql =
        "INSERT INTO chunk_bitmaps (task_id, total_size, completed_bytes, compact_ranges, part_header_crc32, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(task_id) DO UPDATE SET
           total_size = excluded.total_size,
           completed_bytes = excluded.completed_bytes,
           compact_ranges = excluded.compact_ranges,
           part_header_crc32 = COALESCE(excluded.part_header_crc32, chunk_bitmaps.part_header_crc32),
           updated_at_ms = excluded.updated_at_ms;";

    if single_entry {
        let (task_id, entry) = existing_entries[0];
        let task_id_str = task_id.to_string();
        let total_i64 = u64_to_i64(entry.bitmap.total_size(), "total_size")?;
        let done_i64 = u64_to_i64(entry.bitmap.completed_bytes(), "completed_bytes")?;
        let compact = entry.bitmap.to_compact_bytes();
        let crc_i64 = entry.part_header_crc32.map(i64::from);
        let exec_res = {
            let mut upsert_stmt = tx.prepare_cached(upsert_sql)?;
            upsert_stmt.execute(params![
                &task_id_str,
                total_i64,
                done_i64,
                compact,
                crc_i64,
                entry.updated_at_ms
            ])
        };
        match exec_res {
            Ok(_) => {
                flushed_counts.push((task_id, entry.ops));
            }
            Err(rusqlite::Error::SqliteFailure(ffi, _))
                if ffi.code == ErrorCode::ConstraintViolation =>
            {
                tracing::warn!(%task_id, "dropping chunk bitmap flush on foreign-key/constraint failure");
                dropped_counts.push((task_id, entry.ops));
            }
            Err(e) => {
                return Err(e.into());
            }
        }
    } else {
        for (task_id, entry) in existing_entries {
            let task_id_str = task_id.to_string();
            let total_i64 = u64_to_i64(entry.bitmap.total_size(), "total_size")?;
            let done_i64 = u64_to_i64(entry.bitmap.completed_bytes(), "completed_bytes")?;
            let compact = entry.bitmap.to_compact_bytes();
            let crc_i64 = entry.part_header_crc32.map(i64::from);

            let mut sp = tx.savepoint()?;
            let exec_res = {
                let mut upsert_stmt = sp.prepare_cached(upsert_sql)?;
                upsert_stmt.execute(params![
                    &task_id_str,
                    total_i64,
                    done_i64,
                    compact,
                    crc_i64,
                    entry.updated_at_ms
                ])
            };
            match exec_res {
                Ok(_) => {
                    sp.commit()?;
                    flushed_counts.push((task_id, entry.ops));
                }
                Err(rusqlite::Error::SqliteFailure(ffi, _))
                    if ffi.code == ErrorCode::ConstraintViolation =>
                {
                    let _ = sp.rollback();
                    tracing::warn!(%task_id, "dropping chunk bitmap flush on foreign-key/constraint failure");
                    dropped_counts.push((task_id, entry.ops));
                }
                Err(e) => {
                    return Err(e.into());
                }
            }
        }
    }

    let _seq_guard = SeqGuard::begin(&cfg.flush_seq);
    tx.commit()?;

    {
        let mut overlay = cfg.overlay.write().unwrap_or_else(|p| p.into_inner());
        for (task_id, ops_dropped) in dropped_counts {
            if let Some(slot) = overlay.get_mut(&task_id) {
                if slot.0 <= ops_dropped {
                    overlay.remove(&task_id);
                } else {
                    slot.0 -= ops_dropped;
                }
            }
        }
        for (task_id, ops_flushed) in &flushed_counts {
            if let Some(slot) = overlay.get_mut(task_id) {
                if slot.0 <= *ops_flushed {
                    overlay.remove(task_id);
                } else {
                    slot.0 -= *ops_flushed;
                }
            }
        }
    }
    drop(_seq_guard);

    let flushed_len = flushed_counts.len() as u64;
    pending.clear();
    *pending_ops = 0;
    if flushed_len > 0 {
        cfg.metrics
            .total_bitmap_flushes
            .fetch_add(flushed_len, Ordering::Relaxed);
        cfg.metrics
            .total_bitmap_batches
            .fetch_add(1, Ordering::Relaxed);
        cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
    }
    if let Err(err) = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready) {
        tracing::warn!(
            db_path = %cfg.db_path.display(),
            error = %err,
            "post-commit WAL sidecar permission check failed"
        );
    }
    Ok(())
}

fn handle_immediate_command(
    conn: &mut Connection,
    cmd: WriteCommand,
    cfg: &WriterConfig,
    sidecar_ready: &mut bool,
) {
    match cmd {
        WriteCommand::EnsureNamespace {
            namespace,
            app_kind,
            api_id,
            home_dc,
            now_ms,
            reply,
        } => {
            let res = ensure_namespace_tx(conn, &namespace, &app_kind, api_id, home_dc, now_ms);
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::UpsertNamespaceProfile { record, reply } => {
            let res = upsert_namespace_profile_tx(conn, &record);
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::DeleteNamespace { namespace, reply } => {
            let res = delete_namespace_tx(conn, &namespace, &cfg.overlay, &cfg.flush_seq);
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::UpsertTask {
            task,
            part_header_crc32,
            reply,
        } => {
            let res = upsert_task_tx(conn, &task, part_header_crc32, &cfg.overlay, &cfg.flush_seq);
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::UpdateTaskState {
            id,
            next,
            last_error,
            clear_error,
            rate_limit_until_ms,
            now_ms,
            reply,
        } => {
            let res = update_task_state_tx(
                conn,
                id,
                next,
                last_error,
                clear_error,
                rate_limit_until_ms,
                now_ms,
            );
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::DeleteTask { id, reply } => {
            let res = delete_task_tx(conn, id, &cfg.overlay, &cfg.flush_seq);
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::ResetBitmap {
            task_id,
            total_size,
            now_ms,
            reply,
        } => {
            let res = reset_bitmap_tx(
                conn,
                task_id,
                total_size,
                now_ms,
                &cfg.overlay,
                &cfg.flush_seq,
            );
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::RecordHistory { entry, reply } => {
            let res = record_history_tx(conn, &entry);
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::UpsertPeers {
            namespace,
            peers,
            now_ms,
            reply,
        } => {
            let res = upsert_peers_tx(conn, &namespace, &peers, now_ms);
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::SaveDcEndpoints {
            namespace,
            endpoints,
            now_ms,
            reply,
        } => {
            let res = save_dc_endpoints_tx(conn, &namespace, &endpoints, now_ms);
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::SaveUpdatesState {
            namespace,
            state,
            now_ms,
            reply,
        } => {
            let res = save_updates_state_tx(conn, &namespace, &state, now_ms);
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::SaveConfigAudit {
            namespace,
            summary,
            now_ms,
            reply,
        } => {
            let res = save_config_audit_tx(conn, &namespace, &summary, now_ms);
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::SaveAppMetadata {
            key,
            value_json,
            now_ms,
            reply,
        } => {
            let res = save_app_metadata_tx(conn, &key, &value_json, now_ms);
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::SaveSessionSplit {
            namespace,
            session,
            peers,
            now_ms,
            reply,
        } => {
            let res = save_session_split_tx(conn, &namespace, &session, &peers, now_ms);
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::ImportPrepared {
            items,
            now_ms,
            reply,
        } => {
            let res = import_prepared_tx(conn, &items, now_ms);
            if res.is_ok() {
                cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                let _ = maybe_enforce_sidecar_permissions(&cfg.db_path, sidecar_ready);
            }
            let _ = reply.send(res);
        }
        WriteCommand::Flush { reply } => {
            let _ = reply.send(maybe_enforce_sidecar_permissions(
                &cfg.db_path,
                sidecar_ready,
            ));
        }
        WriteCommand::CheckpointTruncate { reply } => {
            let res = checkpoint_truncate_impl(conn, cfg, sidecar_ready);
            let _ = reply.send(res);
        }
        WriteCommand::MarkChunkDone { .. } | WriteCommand::Shutdown { .. } => {}
    }
}

fn reply_flush_error(cmd: WriteCommand, err: StorageError) {
    match cmd {
        WriteCommand::EnsureNamespace { reply, .. }
        | WriteCommand::UpsertNamespaceProfile { reply, .. }
        | WriteCommand::DeleteNamespace { reply, .. }
        | WriteCommand::UpsertTask { reply, .. }
        | WriteCommand::DeleteTask { reply, .. }
        | WriteCommand::ResetBitmap { reply, .. }
        | WriteCommand::RecordHistory { reply, .. }
        | WriteCommand::UpsertPeers { reply, .. }
        | WriteCommand::SaveDcEndpoints { reply, .. }
        | WriteCommand::SaveUpdatesState { reply, .. }
        | WriteCommand::SaveConfigAudit { reply, .. }
        | WriteCommand::SaveAppMetadata { reply, .. }
        | WriteCommand::SaveSessionSplit { reply, .. }
        | WriteCommand::ImportPrepared { reply, .. }
        | WriteCommand::Flush { reply }
        | WriteCommand::CheckpointTruncate { reply }
        | WriteCommand::Shutdown { reply } => {
            let _ = reply.send(Err(err));
        }
        WriteCommand::UpdateTaskState { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        WriteCommand::MarkChunkDone { .. } => {}
    }
}

fn checkpoint_truncate_impl(
    conn: &Connection,
    cfg: &WriterConfig,
    sidecar_ready: &mut bool,
) -> Result<(), StorageError> {
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    cfg.metrics
        .wal_checkpoint_count
        .fetch_add(1, Ordering::Relaxed);
    *sidecar_ready = false;
    enforce_db_sidecar_permissions(&cfg.db_path)?;
    Ok(())
}

fn ensure_namespace_in_tx(
    conn: &Connection,
    ns: &Namespace,
    app_kind: &str,
    api_id: Option<i32>,
    home_dc: i32,
    now_ms: i64,
) -> Result<(), StorageError> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO namespaces (namespace, app_kind, api_id, home_dc, created_at_ms, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)
         ON CONFLICT(namespace) DO NOTHING;",
    )?;
    stmt.execute(params![ns.as_str(), app_kind, api_id, home_dc, now_ms])?;
    Ok(())
}

fn ensure_namespace_tx(
    conn: &mut Connection,
    ns: &Namespace,
    app_kind: &str,
    api_id: Option<i32>,
    home_dc: i32,
    now_ms: i64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure_namespace_in_tx(&tx, ns, app_kind, api_id, home_dc, now_ms)?;
    tx.commit()?;
    Ok(())
}

fn upsert_namespace_profile_in_tx(
    tx: &Connection,
    rec: &NamespaceRecord,
) -> Result<(), StorageError> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO namespaces (
             namespace, app_kind, api_id, home_dc, user_id, username, first_name, last_name,
             is_bot, secret_ref, created_at_ms, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(namespace) DO UPDATE SET
             app_kind = excluded.app_kind,
             api_id = excluded.api_id,
             home_dc = excluded.home_dc,
             user_id = excluded.user_id,
             username = excluded.username,
             first_name = excluded.first_name,
             last_name = excluded.last_name,
             is_bot = excluded.is_bot,
             secret_ref = excluded.secret_ref,
             updated_at_ms = excluded.updated_at_ms;",
    )?;
    stmt.execute(params![
        rec.namespace.as_str(),
        rec.app_kind,
        rec.api_id,
        rec.home_dc,
        rec.user_id,
        rec.username,
        rec.first_name,
        rec.last_name,
        i64::from(rec.is_bot),
        rec.secret_ref,
        rec.created_at_ms,
        rec.updated_at_ms,
    ])?;
    Ok(())
}

fn upsert_namespace_profile_tx(
    conn: &mut Connection,
    rec: &NamespaceRecord,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    upsert_namespace_profile_in_tx(&tx, rec)?;
    tx.commit()?;
    Ok(())
}

fn delete_namespace_tx(
    conn: &mut Connection,
    ns: &Namespace,
    overlay: &OverlayMap,
    flush_seq: &AtomicU64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut task_ids: Vec<TransferId> = Vec::new();
    {
        let mut stmt = tx.prepare_cached("SELECT id FROM tasks WHERE namespace = ?1;")?;
        let rows = stmt.query_map(params![ns.as_str()], |row| row.get::<_, String>(0))?;
        for r in rows {
            if let Ok(id) = r?.parse::<TransferId>() {
                task_ids.push(id);
            }
        }
    }
    {
        let mut audit_stmt = tx.prepare_cached("DELETE FROM config_audit WHERE namespace = ?1;")?;
        audit_stmt.execute(params![ns.as_str()])?;
    }
    {
        let mut stmt = tx.prepare_cached("DELETE FROM namespaces WHERE namespace = ?1;")?;
        stmt.execute(params![ns.as_str()])?;
    }
    let _seq_guard = SeqGuard::begin(flush_seq);
    tx.commit()?;

    if !task_ids.is_empty() {
        let mut guard = overlay.write().unwrap_or_else(|p| p.into_inner());
        for id in task_ids {
            guard.remove(&id);
        }
    }
    Ok(())
}

fn upsert_task_tx(
    conn: &mut Connection,
    task: &TransferTask,
    part_header_crc32: Option<u32>,
    overlay: &OverlayMap,
    flush_seq: &AtomicU64,
) -> Result<(), StorageError> {
    let media_json = task
        .media
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| StorageError::Sqlite(format!("serialize media_json: {e}")))?;
    let source_link_json = task
        .source_link
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| StorageError::Sqlite(format!("serialize source_link_json: {e}")))?;
    let dest_str = task
        .destination
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let staging_str = task
        .staging_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let total_size_i64 = u64_to_i64(task.bitmap.total_size(), "total_size")?;
    let completed_i64 = u64_to_i64(task.bitmap.completed_bytes(), "completed_bytes")?;
    let compact = task.bitmap.to_compact_bytes();

    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure_namespace_in_tx(&tx, &task.namespace, "builtin", None, 2, task.created_at_ms)?;

    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO tasks (
                 id, namespace, kind, state, total_size, media_json, source_link_json,
                 destination, staging_path, created_at_ms, updated_at_ms, rate_limit_until_ms,
                 attempt, last_error
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(id) DO UPDATE SET
                 namespace = excluded.namespace,
                 kind = excluded.kind,
                 state = excluded.state,
                 total_size = excluded.total_size,
                 media_json = excluded.media_json,
                 source_link_json = excluded.source_link_json,
                 destination = excluded.destination,
                 staging_path = excluded.staging_path,
                 updated_at_ms = excluded.updated_at_ms,
                 rate_limit_until_ms = excluded.rate_limit_until_ms,
                 attempt = excluded.attempt,
                 last_error = excluded.last_error;",
        )?;
        stmt.execute(params![
            task.id.to_string(),
            task.namespace.as_str(),
            transfer_kind_to_str(task.kind),
            transfer_state_to_str(task.state),
            total_size_i64,
            media_json,
            source_link_json,
            dest_str,
            staging_str,
            task.created_at_ms,
            task.updated_at_ms,
            task.rate_limit_until_ms,
            i64::from(task.attempt),
            task.last_error,
        ])?;
    }

    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO chunk_bitmaps (task_id, total_size, completed_bytes, compact_ranges, part_header_crc32, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(task_id) DO UPDATE SET
                 total_size = excluded.total_size,
                 completed_bytes = excluded.completed_bytes,
                 compact_ranges = excluded.compact_ranges,
                 part_header_crc32 = COALESCE(excluded.part_header_crc32, chunk_bitmaps.part_header_crc32),
                 updated_at_ms = excluded.updated_at_ms;",
        )?;
        stmt.execute(params![
            task.id.to_string(),
            total_size_i64,
            completed_i64,
            compact,
            part_header_crc32.map(i64::from),
            task.updated_at_ms,
        ])?;
    }

    let _seq_guard = SeqGuard::begin(flush_seq);
    tx.commit()?;

    {
        let mut guard = overlay.write().unwrap_or_else(|p| p.into_inner());
        guard.remove(&task.id);
    }
    Ok(())
}

fn update_task_state_tx(
    conn: &mut Connection,
    id: TransferId,
    next: TransferState,
    last_error: Option<String>,
    clear_error: bool,
    rate_limit_until_ms: Option<i64>,
    now_ms: i64,
) -> Result<TransferTask, StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut task = load_task_row(&tx, id)?
        .ok_or_else(|| StorageError::Sqlite(format!("task '{id}' not found")))?;

    task.transition_to(next, now_ms)?;
    if next == TransferState::WaitingRateLimit {
        task.rate_limit_until_ms = rate_limit_until_ms;
    }
    if clear_error {
        task.last_error = None;
    } else if let Some(err) = last_error {
        task.last_error = Some(err);
    }

    {
        let mut stmt = tx.prepare_cached(
            "UPDATE tasks
             SET state = ?1,
                 updated_at_ms = ?2,
                 rate_limit_until_ms = ?3,
                 attempt = ?4,
                 last_error = ?5
             WHERE id = ?6;",
        )?;
        stmt.execute(params![
            transfer_state_to_str(task.state),
            task.updated_at_ms,
            task.rate_limit_until_ms,
            i64::from(task.attempt),
            task.last_error,
            task.id.to_string(),
        ])?;
    }

    if task.state.is_terminal() || task.state == TransferState::Failed {
        let total_bytes = u64_to_i64(task.bitmap.total_size(), "total_size")?;
        let duration_ms = task.updated_at_ms.saturating_sub(task.created_at_ms);
        let dest_str = task
            .destination
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());
        let mut stmt = tx.prepare_cached(
            "INSERT INTO transfer_history (
                 task_id, namespace, kind, final_state, destination, total_bytes,
                 duration_ms, completed_at_ms, error_summary
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9);",
        )?;
        stmt.execute(params![
            task.id.to_string(),
            task.namespace.as_str(),
            transfer_kind_to_str(task.kind),
            transfer_state_to_str(task.state),
            dest_str,
            total_bytes,
            duration_ms,
            task.updated_at_ms,
            task.last_error,
        ])?;
    }

    tx.commit()?;
    Ok(task)
}

fn delete_task_tx(
    conn: &mut Connection,
    id: TransferId,
    overlay: &OverlayMap,
    flush_seq: &AtomicU64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    {
        let mut stmt = tx.prepare_cached("DELETE FROM tasks WHERE id = ?1;")?;
        stmt.execute(params![id.to_string()])?;
    }
    let _seq_guard = SeqGuard::begin(flush_seq);
    tx.commit()?;
    let mut guard = overlay.write().unwrap_or_else(|p| p.into_inner());
    guard.remove(&id);
    Ok(())
}

fn reset_bitmap_tx(
    conn: &mut Connection,
    task_id: TransferId,
    total_size: u64,
    now_ms: i64,
    overlay: &OverlayMap,
    flush_seq: &AtomicU64,
) -> Result<(), StorageError> {
    let total_i64 = u64_to_i64(total_size, "total_size")?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    {
        let mut stmt = tx.prepare_cached(
            "UPDATE chunk_bitmaps
             SET total_size = ?1,
                 completed_bytes = 0,
                 compact_ranges = ?2,
                 part_header_crc32 = NULL,
                 updated_at_ms = ?3
             WHERE task_id = ?4;",
        )?;
        stmt.execute(params![
            total_i64,
            Vec::<u8>::new(),
            now_ms,
            task_id.to_string()
        ])?;
    }
    let _seq_guard = SeqGuard::begin(flush_seq);
    tx.commit()?;
    let mut guard = overlay.write().unwrap_or_else(|p| p.into_inner());
    guard.remove(&task_id);
    Ok(())
}

fn record_history_tx(
    conn: &mut Connection,
    entry: &TransferHistoryEntry,
) -> Result<(), StorageError> {
    let total_i64 = u64_to_i64(entry.total_bytes, "total_bytes")?;
    let dest = entry
        .destination
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure_namespace_in_tx(
        &tx,
        &entry.namespace,
        "builtin",
        None,
        2,
        entry.completed_at_ms,
    )?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO transfer_history (
                 task_id, namespace, kind, final_state, destination, total_bytes,
                 duration_ms, completed_at_ms, error_summary
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9);",
        )?;
        stmt.execute(params![
            entry.task_id.to_string(),
            entry.namespace.as_str(),
            transfer_kind_to_str(entry.kind),
            transfer_state_to_str(entry.final_state),
            dest,
            total_i64,
            entry.duration_ms,
            entry.completed_at_ms,
            entry.error_summary,
        ])?;
    }
    tx.commit()?;
    Ok(())
}

fn delete_peers_in_tx(tx: &Connection, ns: &Namespace) -> Result<(), StorageError> {
    let mut stmt = tx.prepare_cached("DELETE FROM peer_cache WHERE namespace = ?1;")?;
    stmt.execute(params![ns.as_str()])?;
    Ok(())
}

fn delete_updates_state_in_tx(tx: &Connection, ns: &Namespace) -> Result<(), StorageError> {
    {
        let mut del_u = tx.prepare_cached("DELETE FROM updates_state WHERE namespace = ?1;")?;
        del_u.execute(params![ns.as_str()])?;
    }
    {
        let mut del_c =
            tx.prepare_cached("DELETE FROM channel_updates_state WHERE namespace = ?1;")?;
        del_c.execute(params![ns.as_str()])?;
    }
    Ok(())
}

fn upsert_peers_in_tx(
    tx: &Connection,
    ns: &Namespace,
    peers: &[CachedPeerRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    if peers.is_empty() {
        return Ok(());
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO peer_cache (
             namespace, peer_kind, peer_id, access_hash, bot, is_self,
             username, title, phone, contacts_hash, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(namespace, peer_kind, peer_id) DO UPDATE SET
             access_hash = COALESCE(excluded.access_hash, peer_cache.access_hash),
             bot = COALESCE(excluded.bot, peer_cache.bot),
             is_self = COALESCE(excluded.is_self, peer_cache.is_self),
             username = COALESCE(excluded.username, peer_cache.username),
             title = COALESCE(excluded.title, peer_cache.title),
             phone = COALESCE(excluded.phone, peer_cache.phone),
             contacts_hash = COALESCE(excluded.contacts_hash, peer_cache.contacts_hash),
             updated_at_ms = excluded.updated_at_ms;",
    )?;
    for p in peers {
        stmt.execute(params![
            ns.as_str(),
            peer_kind_to_str(p.kind),
            p.id,
            p.access_hash,
            p.bot.map(i64::from),
            p.is_self.map(i64::from),
            p.username,
            p.title,
            p.phone,
            p.contacts_hash,
            now_ms,
        ])?;
    }
    Ok(())
}

fn upsert_peers_tx(
    conn: &mut Connection,
    ns: &Namespace,
    peers: &[CachedPeerRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure_namespace_in_tx(&tx, ns, "builtin", None, 2, now_ms)?;
    upsert_peers_in_tx(&tx, ns, peers, now_ms)?;
    tx.commit()?;
    Ok(())
}

fn save_dc_endpoints_in_tx(
    tx: &Connection,
    ns: &Namespace,
    endpoints: &[DcEndpointRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    {
        let mut del = tx.prepare_cached("DELETE FROM dc_endpoints WHERE namespace = ?1;")?;
        del.execute(params![ns.as_str()])?;
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO dc_endpoints (
             namespace, dc_id, ipv4, ipv6, media_only_addr, cdn_addr, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
    )?;
    for ep in endpoints {
        stmt.execute(params![
            ns.as_str(),
            ep.dc_id,
            ep.ipv4,
            ep.ipv6,
            ep.media_only_addr,
            ep.cdn_addr,
            now_ms,
        ])?;
    }
    Ok(())
}

fn save_dc_endpoints_tx(
    conn: &mut Connection,
    ns: &Namespace,
    endpoints: &[DcEndpointRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure_namespace_in_tx(&tx, ns, "builtin", None, 2, now_ms)?;
    save_dc_endpoints_in_tx(&tx, ns, endpoints, now_ms)?;
    tx.commit()?;
    Ok(())
}

fn save_updates_state_in_tx(
    tx: &Connection,
    ns: &Namespace,
    state: &SnapshotUpdatesState,
    now_ms: i64,
) -> Result<(), StorageError> {
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO updates_state (namespace, pts, qts, date, seq, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(namespace) DO UPDATE SET
                 pts = excluded.pts,
                 qts = excluded.qts,
                 date = excluded.date,
                 seq = excluded.seq,
                 updated_at_ms = excluded.updated_at_ms;",
        )?;
        stmt.execute(params![
            ns.as_str(),
            state.pts,
            state.qts,
            state.date,
            state.seq,
            now_ms
        ])?;
    }
    {
        let mut del =
            tx.prepare_cached("DELETE FROM channel_updates_state WHERE namespace = ?1;")?;
        del.execute(params![ns.as_str()])?;
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO channel_updates_state (namespace, channel_id, pts, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4);",
    )?;
    for ch in &state.channels {
        stmt.execute(params![ns.as_str(), ch.id, ch.pts, now_ms])?;
    }
    Ok(())
}

fn save_updates_state_tx(
    conn: &mut Connection,
    ns: &Namespace,
    state: &SnapshotUpdatesState,
    now_ms: i64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure_namespace_in_tx(&tx, ns, "builtin", None, 2, now_ms)?;
    save_updates_state_in_tx(&tx, ns, state, now_ms)?;
    tx.commit()?;
    Ok(())
}

fn save_config_audit_tx(
    conn: &mut Connection,
    ns: &Namespace,
    summary: &RedactedConfigSummary,
    now_ms: i64,
) -> Result<(), StorageError> {
    let summary_json = serde_json::to_string(summary)
        .map_err(|e| StorageError::Sqlite(format!("serialize config audit: {e}")))?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO config_audit (namespace, changed_at_ms, summary_json) VALUES (?1, ?2, ?3);",
        )?;
        stmt.execute(params![ns.as_str(), now_ms, summary_json])?;
    }
    tx.commit()?;
    Ok(())
}

fn save_app_metadata_tx(
    conn: &mut Connection,
    key: &str,
    value_json: &str,
    now_ms: i64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO app_metadata (key, value_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                 value_json = excluded.value_json,
                 updated_at_ms = excluded.updated_at_ms;",
        )?;
        stmt.execute(params![key, value_json, now_ms])?;
    }
    tx.commit()?;
    Ok(())
}

struct ExistingNamespaceRow {
    user_id: Option<i64>,
    username: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    is_bot: i64,
    created_at_ms: i64,
}

fn save_session_split_in_tx(
    tx: &Connection,
    ns: &Namespace,
    session: &PreparedSessionMeta,
    peers: &[CachedPeerRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    let existing: Option<ExistingNamespaceRow> = {
        let mut stmt = tx.prepare_cached(
            "SELECT user_id, username, first_name, last_name, is_bot, created_at_ms
             FROM namespaces WHERE namespace = ?1;",
        )?;
        stmt.query_row(params![ns.as_str()], |r| {
            Ok(ExistingNamespaceRow {
                user_id: r.get(0)?,
                username: r.get(1)?,
                first_name: r.get(2)?,
                last_name: r.get(3)?,
                is_bot: r.get(4)?,
                created_at_ms: r.get(5)?,
            })
        })
        .optional()?
    };

    let (rec, purge_stale_peers) = match existing {
        Some(prev) => {
            let user_changed = session.user_id.is_some() && prev.user_id != session.user_id;
            let (username, first_name, last_name, is_bot) = if session.overwrite_profile_fields {
                (
                    session.username.clone(),
                    session.first_name.clone(),
                    session.last_name.clone(),
                    session.is_bot,
                )
            } else if user_changed {
                (None, None, None, false)
            } else {
                (
                    prev.username,
                    prev.first_name,
                    prev.last_name,
                    prev.is_bot != 0,
                )
            };
            (
                NamespaceRecord {
                    namespace: ns.clone(),
                    app_kind: session.app_kind.clone(),
                    api_id: session.api_id,
                    home_dc: session.home_dc,
                    user_id: session.user_id.or(prev.user_id),
                    username,
                    first_name,
                    last_name,
                    is_bot,
                    secret_ref: Some(session.secret_ref.clone()),
                    created_at_ms: prev.created_at_ms,
                    updated_at_ms: now_ms,
                },
                user_changed || session.overwrite_profile_fields,
            )
        }
        None => {
            let mut rec = NamespaceRecord::new(
                ns.clone(),
                session.app_kind.clone(),
                session.api_id,
                session.home_dc,
                now_ms,
            );
            rec.user_id = session.user_id;
            rec.username = session.username.clone();
            rec.first_name = session.first_name.clone();
            rec.last_name = session.last_name.clone();
            rec.is_bot = session.is_bot;
            rec.secret_ref = Some(session.secret_ref.clone());
            (rec, false)
        }
    };

    upsert_namespace_profile_in_tx(tx, &rec)?;
    save_dc_endpoints_in_tx(tx, ns, &session.dc_endpoints, now_ms)?;
    save_updates_state_in_tx(tx, ns, &session.updates_state, now_ms)?;
    if purge_stale_peers {
        delete_peers_in_tx(tx, ns)?;
    }
    upsert_peers_in_tx(tx, ns, peers, now_ms)?;
    Ok(())
}

fn save_session_split_tx(
    conn: &mut Connection,
    ns: &Namespace,
    session: &PreparedSessionMeta,
    peers: &[CachedPeerRecord],
    now_ms: i64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    save_session_split_in_tx(&tx, ns, session, peers, now_ms)?;
    tx.commit()?;
    Ok(())
}

fn import_prepared_tx(
    conn: &mut Connection,
    items: &[PreparedNamespaceImport],
    now_ms: i64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for item in items {
        let ns = &item.namespace;
        if let Some(ref sess) = item.session {
            save_session_split_in_tx(&tx, ns, sess, &item.peers, now_ms)?;
        } else {
            let existing_created_at: Option<i64> = {
                let mut stmt = tx
                    .prepare_cached("SELECT created_at_ms FROM namespaces WHERE namespace = ?1;")?;
                stmt.query_row(params![ns.as_str()], |r| r.get(0))
                    .optional()?
            };
            let rec = NamespaceRecord {
                namespace: ns.clone(),
                app_kind: item.app_kind.clone(),
                api_id: item.api_id,
                home_dc: item.home_dc,
                user_id: item.user_id,
                username: item.username.clone(),
                first_name: item.first_name.clone(),
                last_name: item.last_name.clone(),
                is_bot: item.is_bot,
                secret_ref: None,
                created_at_ms: existing_created_at.unwrap_or(now_ms),
                updated_at_ms: now_ms,
            };
            upsert_namespace_profile_in_tx(&tx, &rec)?;
            save_dc_endpoints_in_tx(&tx, ns, &item.dc_endpoints, now_ms)?;
            delete_peers_in_tx(&tx, ns)?;
            upsert_peers_in_tx(&tx, ns, &item.peers, now_ms)?;
            if let Some(ref state) = item.updates_state {
                save_updates_state_in_tx(&tx, ns, state, now_ms)?;
            } else {
                delete_updates_state_in_tx(&tx, ns)?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn load_bitmap_row(
    conn: &Connection,
    task_id: TransferId,
) -> Result<Option<(ChunkBitmap, Option<u32>)>, StorageError> {
    let row: Option<(i64, Vec<u8>, Option<i64>)> = {
        let mut stmt = conn.prepare_cached(
            "SELECT total_size, compact_ranges, part_header_crc32 FROM chunk_bitmaps WHERE task_id = ?1;",
        )?;
        stmt.query_row(params![task_id.to_string()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?
    };
    let Some((total_i64, compact, crc_opt)) = row else {
        return Ok(None);
    };
    let total_size = i64_to_u64(total_i64, "total_size")?;
    let bm = ChunkBitmap::from_compact_bytes(total_size, &compact)?;
    let crc = crc_opt
        .map(|v| {
            u32::try_from(v).map_err(|_| {
                StorageError::DatabaseCorrupted(format!("invalid part_header_crc32 {v}"))
            })
        })
        .transpose()?;
    Ok(Some((bm, crc)))
}

pub(crate) fn load_task_row(
    conn: &Connection,
    task_id: TransferId,
) -> Result<Option<TransferTask>, StorageError> {
    let row: Option<TaskRawRow> = {
        let mut stmt = conn.prepare_cached(
            "SELECT t.id, t.namespace, t.kind, t.state, t.total_size, t.media_json, t.source_link_json,
                    t.destination, t.staging_path, t.created_at_ms, t.updated_at_ms,
                    t.rate_limit_until_ms, t.attempt, t.last_error,
                    b.compact_ranges
             FROM tasks t
             LEFT JOIN chunk_bitmaps b ON b.task_id = t.id
             WHERE t.id = ?1;",
        )?;
        stmt.query_row(params![task_id.to_string()], row_to_raw_task)
            .optional()?
    };
    row.map(raw_task_to_domain).transpose()
}

pub(crate) struct TaskRawRow {
    pub id: String,
    pub namespace: String,
    pub kind: String,
    pub state: String,
    pub total_size: i64,
    pub media_json: Option<String>,
    pub source_link_json: Option<String>,
    pub destination: Option<String>,
    pub staging_path: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub rate_limit_until_ms: Option<i64>,
    pub attempt: i64,
    pub last_error: Option<String>,
    pub compact_ranges: Option<Vec<u8>>,
}

pub(crate) fn row_to_raw_task(r: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRawRow> {
    Ok(TaskRawRow {
        id: r.get(0)?,
        namespace: r.get(1)?,
        kind: r.get(2)?,
        state: r.get(3)?,
        total_size: r.get(4)?,
        media_json: r.get(5)?,
        source_link_json: r.get(6)?,
        destination: r.get(7)?,
        staging_path: r.get(8)?,
        created_at_ms: r.get(9)?,
        updated_at_ms: r.get(10)?,
        rate_limit_until_ms: r.get(11)?,
        attempt: r.get(12)?,
        last_error: r.get(13)?,
        compact_ranges: r.get(14)?,
    })
}

pub(crate) fn raw_task_to_domain(raw: TaskRawRow) -> Result<TransferTask, StorageError> {
    use crate::models::{transfer_kind_from_str, transfer_state_from_str};

    let id: TransferId = raw.id.parse()?;
    let namespace = Namespace::new(&raw.namespace)?;
    let kind = transfer_kind_from_str(&raw.kind)?;
    let state = transfer_state_from_str(&raw.state)?;
    let total_size = i64_to_u64(raw.total_size, "total_size")?;
    let bitmap = match raw.compact_ranges {
        Some(bytes) => ChunkBitmap::from_compact_bytes(total_size, &bytes)?,
        None => ChunkBitmap::new(total_size),
    };
    let media = raw
        .media_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| StorageError::DatabaseCorrupted(format!("corrupt media_json: {e}")))?;
    let source_link = raw
        .source_link_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| StorageError::DatabaseCorrupted(format!("corrupt source_link_json: {e}")))?;
    let attempt = u32::try_from(raw.attempt)
        .map_err(|_| StorageError::DatabaseCorrupted(format!("invalid attempt {}", raw.attempt)))?;

    Ok(TransferTask {
        id,
        namespace,
        kind,
        state,
        media,
        source_link,
        destination: raw.destination.map(PathBuf::from),
        staging_path: raw.staging_path.map(PathBuf::from),
        bitmap,
        created_at_ms: raw.created_at_ms,
        updated_at_ms: raw.updated_at_ms,
        rate_limit_until_ms: raw.rate_limit_until_ms,
        attempt,
        last_error: raw.last_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_scales_exponentially_and_caps_at_two_seconds() {
        let base = Duration::from_millis(25);
        assert_eq!(next_flush_backoff(base, 1), Duration::from_millis(25));
        assert_eq!(next_flush_backoff(base, 2), Duration::from_millis(50));
        assert_eq!(next_flush_backoff(base, 3), Duration::from_millis(100));
        assert_eq!(
            next_flush_backoff(base, 10),
            Duration::from_secs(1) + Duration::from_millis(600)
        );
        assert_eq!(
            next_flush_backoff(Duration::from_millis(100), 10),
            Duration::from_secs(2)
        );
        // Zero flush_interval still enforces >=10ms floor so errors never spin at 0ms.
        assert!(next_flush_backoff(Duration::ZERO, 1) >= Duration::from_millis(10));
    }

    #[tokio::test]
    async fn writer_actor_decrements_overlay_when_stage_chunk_done_fails() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("tdl.sqlite");
        let conn = crate::migrations::open_writer_connection(&db_path, 100).expect("open");
        let task = TransferTask::new(
            Namespace::default(),
            tdl_core::TransferKind::Download,
            8192,
            100,
        );
        let overlay: OverlayMap = Arc::new(RwLock::new(HashMap::new()));
        let flush_seq = Arc::new(AtomicU64::new(0));
        let metrics = Arc::new(AtomicMetrics::default());
        upsert_task_tx(&mut { conn }, &task, None, &overlay, &flush_seq).expect("seed task");

        // Reopen writer connection and corrupt compact_ranges so load_bitmap_row fails in stage_chunk_done.
        let writer_conn = crate::migrations::open_writer_connection(&db_path, 101).expect("reopen");
        writer_conn
            .execute(
                "UPDATE chunk_bitmaps SET compact_ranges = X'FF' WHERE task_id = ?1;",
                params![task.id.to_string()],
            )
            .expect("corrupt bitmap");

        {
            let mut guard = overlay.write().expect("overlay write lock");
            let mut bm = ChunkBitmap::new(8192);
            bm.mark_range_done(0, 4096).expect("mark");
            guard.insert(task.id, (1, bm));
        }

        let (tx, rx) = mpsc::channel(8);
        let rt = tokio::runtime::Handle::current();
        let cfg = WriterConfig {
            db_path,
            flush_interval: Duration::from_millis(20),
            flush_batch_size: 16,
            overlay: Arc::clone(&overlay),
            flush_seq,
            metrics,
        };
        let join = tokio::task::spawn_blocking(move || run_writer_actor(rt, writer_conn, rx, cfg));

        tx.send(WriteCommand::MarkChunkDone {
            task_id: task.id,
            total_size: 8192,
            offset: 0,
            len: 4096,
            part_header_crc32: None,
            now_ms: 200,
        })
        .await
        .expect("send mark");

        let (reply, done_rx) = oneshot::channel();
        tx.send(WriteCommand::Shutdown { reply })
            .await
            .expect("send shutdown");
        done_rx.await.expect("reply").expect("shutdown ok");
        join.await.expect("actor join");

        assert!(
            overlay.read().expect("overlay read lock").is_empty(),
            "overlay entry must be cleaned up when stage_chunk_done fails"
        );
    }
}
