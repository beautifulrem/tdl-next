use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, OptionalExtension, params};
use tdl_core::{ChunkBitmap, TransferId};
use tokio::sync::mpsc;

use super::dispatch::{
    checkpoint_truncate_impl, handle_immediate_command, maybe_enforce_sidecar_permissions,
    reply_flush_error,
};
use super::{OverlayMap, SeqGuard, WriteCommand, WriterConfig};
use crate::error::StorageError;
use crate::models::u64_to_i64;
use crate::queries::load_bitmap_row;

struct PendingBitmap {
    bitmap: ChunkBitmap,
    part_header_crc32: Option<u32>,
    updated_at_ms: i64,
    ops: usize,
}

struct ChunkDoneUpdate {
    task_id: TransferId,
    total_size: u64,
    offset: u64,
    len: u64,
    part_header_crc32: Option<u32>,
    now_ms: i64,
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
                    Ok(false) => {}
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
                            if let WriteCommand::Shutdown { reply } = other {
                                drop(conn);
                                let _ = reply.send(Err(e));
                                return;
                            }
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
                        drop(conn);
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

    let upsert_sql =
        "INSERT INTO chunk_bitmaps (task_id, total_size, completed_bytes, compact_ranges, part_header_crc32, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(task_id) DO UPDATE SET
           total_size = excluded.total_size,
           completed_bytes = excluded.completed_bytes,
           compact_ranges = excluded.compact_ranges,
           part_header_crc32 = COALESCE(excluded.part_header_crc32, chunk_bitmaps.part_header_crc32),
           updated_at_ms = excluded.updated_at_ms;";

    if existing_entries.len() == 1 {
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
            Ok(_) => flushed_counts.push((task_id, entry.ops)),
            Err(rusqlite::Error::SqliteFailure(ffi, _))
                if ffi.code == ErrorCode::ConstraintViolation =>
            {
                tracing::warn!(%task_id, "dropping chunk bitmap flush on foreign-key/constraint failure");
                dropped_counts.push((task_id, entry.ops));
            }
            Err(e) => return Err(e.into()),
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
                Err(e) => return Err(e.into()),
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;
    use std::sync::{Arc, RwLock};

    use tdl_core::{Namespace, TransferKind, TransferTask};
    use tokio::sync::oneshot;

    use super::super::tasks::upsert_task_tx;
    use super::*;
    use crate::writer::AtomicMetrics;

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
        assert!(next_flush_backoff(Duration::ZERO, 1) >= Duration::from_millis(10));
    }

    #[tokio::test]
    async fn writer_actor_decrements_overlay_when_stage_chunk_done_fails() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("tdln.sqlite");
        let conn = crate::migrations::open_writer_connection(&db_path, 100).expect("open");
        let task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
        let overlay: OverlayMap = Arc::new(RwLock::new(HashMap::new()));
        let flush_seq = Arc::new(AtomicU64::new(0));
        let metrics = Arc::new(AtomicMetrics::default());
        upsert_task_tx(&mut { conn }, &task, None, &overlay, &flush_seq).expect("seed task");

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
