use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, OptionalExtension, params};
use tdl_core::{ChunkBitmap, TransferId};
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};

use super::{ChunkDoneUpdate, OverlayMap, SeqGuard, WriteCommand, WriterConfig};
use crate::error::StorageError;
use crate::fs_sec::enforce_db_sidecar_permissions;
use crate::models::u64_to_i64;
use crate::queries::load_bitmap_row;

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

pub(crate) fn enforce_sidecar_permissions_or_warn(db_path: &Path, sidecar_ready: &mut bool) {
    if let Err(err) = maybe_enforce_sidecar_permissions(db_path, sidecar_ready) {
        tracing::warn!(
            db_path = %db_path.display(),
            error = %err,
            "post-commit WAL sidecar permission check failed"
        );
    }
}

fn checkpoint_truncate_impl(
    conn: &Connection,
    cfg: &WriterConfig,
    sidecar_ready: &mut bool,
) -> Result<(), StorageError> {
    let (busy, log_frames, checkpointed_frames): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    if busy != 0 {
        tracing::debug!(
            busy,
            log_frames,
            checkpointed_frames,
            "WAL checkpoint remained busy; leaving sidecars intact"
        );
        return Ok(());
    }
    cfg.metrics
        .wal_checkpoint_count
        .fetch_add(1, Ordering::Relaxed);
    *sidecar_ready = false;
    enforce_db_sidecar_permissions(&cfg.db_path)?;
    Ok(())
}

struct PendingBitmap {
    bitmap: ChunkBitmap,
    checks: Vec<crate::chunk_checks::ChunkCheck>,
    part_header_crc32: Option<u32>,
    updated_at_ms: i64,
    ops: usize,
}

#[derive(Default)]
struct WriterState {
    pending: HashMap<TransferId, PendingBitmap>,
    pending_ops: usize,
    flush_deadline: Option<Instant>,
    consecutive_flush_errors: u32,
    sidecar_ready: bool,
}

impl WriterState {
    /// Flushes pending bitmaps and schedules an exponential backoff on failure.
    fn flush_and_reschedule(
        &mut self,
        conn: &mut Connection,
        cfg: &WriterConfig,
    ) -> Result<(), StorageError> {
        let res = flush_pending_bitmaps(
            conn,
            &mut self.pending,
            &mut self.pending_ops,
            cfg,
            &mut self.sidecar_ready,
        );
        match &res {
            Ok(()) => {
                self.consecutive_flush_errors = 0;
                self.flush_deadline = None;
            }
            Err(err) => {
                self.consecutive_flush_errors = self.consecutive_flush_errors.saturating_add(1);
                let backoff = next_flush_backoff(cfg.flush_interval, self.consecutive_flush_errors);
                self.flush_deadline = Instant::now().checked_add(backoff);
                tracing::warn!(
                    consecutive_errors = self.consecutive_flush_errors,
                    backoff_ms = backoff.as_millis() as u64,
                    error = %err,
                    "deferred chunk bitmap flush failed; backing off before retry"
                );
            }
        }
        res
    }
    fn next_command(
        &mut self,
        rt: &tokio::runtime::Handle,
        conn: &mut Connection,
        rx: &mut mpsc::Receiver<WriteCommand>,
        cfg: &WriterConfig,
    ) -> Option<WriteCommand> {
        loop {
            match self.flush_deadline {
                Some(deadline) if !self.pending.is_empty() => {
                    let received = if Instant::now() < deadline {
                        rt.block_on(async { timeout_at(deadline, rx.recv()).await })
                            .ok()
                    } else {
                        None
                    };
                    match received {
                        Some(cmd) => return cmd,
                        None => {
                            let _ = self.flush_and_reschedule(conn, cfg);
                        }
                    }
                }
                _ => return rt.block_on(rx.recv()),
            }
        }
    }
}

pub(crate) fn run_writer_actor(
    rt: tokio::runtime::Handle,
    mut conn: Connection,
    mut rx: mpsc::Receiver<WriteCommand>,
    cfg: WriterConfig,
) {
    let mut state = WriterState::default();

    while let Some(cmd) = state.next_command(&rt, &mut conn, &mut rx, &cfg) {
        match cmd {
            WriteCommand::MarkChunkDone(upd) => {
                if state.pending.is_empty() {
                    // An interval beyond the clock range has no timed flush; batch and explicit flushes still apply.
                    state.flush_deadline = Instant::now().checked_add(cfg.flush_interval);
                }
                let task_id = upd.task_id;
                match stage_chunk_done(&conn, &mut state.pending, &cfg.overlay, upd) {
                    Ok(true) => {
                        state.pending_ops += 1;
                        if state.pending_ops >= cfg.flush_batch_size {
                            let _ = state.flush_and_reschedule(&mut conn, &cfg);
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
                if !state.pending.is_empty()
                    && let Err(e) = state.flush_and_reschedule(&mut conn, &cfg)
                {
                    match other {
                        WriteCommand::Shutdown { reply } => {
                            drop(conn);
                            let _ = reply.send(Err(e));
                            return;
                        }
                        WriteCommand::Flush { reply } => {
                            let _ = reply.send(Err(e));
                        }
                        WriteCommand::Immediate(job) => job(Err(e)),
                        WriteCommand::MarkChunkDone(_) => {}
                    }
                    continue;
                }

                match other {
                    WriteCommand::Shutdown { reply } => {
                        let res = checkpoint_truncate_impl(&conn, &cfg, &mut state.sidecar_ready);
                        drop(conn);
                        let _ = reply.send(res);
                        return;
                    }
                    WriteCommand::Flush { reply } => {
                        let _ = reply.send(maybe_enforce_sidecar_permissions(
                            &cfg.db_path,
                            &mut state.sidecar_ready,
                        ));
                    }
                    WriteCommand::Immediate(job) => {
                        job(Ok((&mut conn, &cfg, &mut state.sidecar_ready)));
                    }
                    WriteCommand::MarkChunkDone(_) => {}
                }
            }
        }
    }

    let _ = flush_pending_bitmaps(
        &mut conn,
        &mut state.pending,
        &mut state.pending_ops,
        &cfg,
        &mut state.sidecar_ready,
    );
    let _ = checkpoint_truncate_impl(&conn, &cfg, &mut state.sidecar_ready);
}

fn next_flush_backoff(base: Duration, consecutive_errors: u32) -> Duration {
    let floor = base.max(Duration::from_millis(10));
    let shift = consecutive_errors.saturating_sub(1).min(6);
    floor
        .saturating_mul(1u32 << shift)
        .min(Duration::from_secs(2))
}

fn decrement_or_remove_overlay(overlay: &OverlayMap, task_id: TransferId, ops: usize) {
    let mut guard = overlay.write().unwrap_or_else(|p| p.into_inner());
    if let Some(slot) = guard.get_mut(&task_id) {
        if slot.checks.len() <= ops {
            guard.remove(&task_id);
        } else {
            slot.checks.drain(..ops);
        }
    }
}

fn task_exists(conn: &Connection, task_id: TransferId) -> Result<bool, StorageError> {
    let mut stmt = conn
        .prepare_cached("SELECT 1 FROM tasks WHERE id = ?1;")
        .map_err(StorageError::from)?;
    stmt.query_row(params![task_id.to_string()], |_| Ok(()))
        .optional()
        .map(|exists| exists.is_some())
        .map_err(StorageError::from)
}

fn stage_chunk_done(
    conn: &Connection,
    pending: &mut HashMap<TransferId, PendingBitmap>,
    overlay: &OverlayMap,
    upd: ChunkDoneUpdate,
) -> Result<bool, StorageError> {
    if let Some(entry) = pending.get_mut(&upd.task_id) {
        if entry.bitmap.total_size() != upd.total_size {
            entry.bitmap = ChunkBitmap::new(upd.total_size);
            entry.part_header_crc32 = None;
            entry.checks.clear();
        }
        entry.checks.extend(upd.check());
        entry.bitmap.mark_range_done(upd.offset, upd.len);
        if let Some(crc) = upd.part_header_crc32 {
            entry.part_header_crc32 = Some(crc);
        }
        entry.updated_at_ms = upd.now_ms;
        entry.ops += 1;
        return Ok(true);
    }

    let task_exists = match task_exists(conn, upd.task_id) {
        Ok(exists) => exists,
        Err(err) => return stage_chunk_done_from_overlay(pending, overlay, upd, err),
    };
    if !task_exists {
        tracing::warn!(task_id = %upd.task_id, "dropping chunk bitmap update for missing or deleted task");
        decrement_or_remove_overlay(overlay, upd.task_id, 1);
        return Ok(false);
    }

    let existing = match load_bitmap_row(conn, upd.task_id) {
        Ok(existing) => existing,
        Err(err) => return stage_chunk_done_from_overlay(pending, overlay, upd, err),
    };
    let (mut bitmap, mut existing_crc) = match existing {
        Some((bm, crc)) if bm.total_size() == upd.total_size => (bm, crc),
        _ => (ChunkBitmap::new(upd.total_size), None),
    };
    bitmap.mark_range_done(upd.offset, upd.len);
    if let Some(crc) = upd.part_header_crc32 {
        existing_crc = Some(crc);
    }

    pending.insert(
        upd.task_id,
        PendingBitmap {
            bitmap,
            checks: upd.check().into_iter().collect(),
            part_header_crc32: existing_crc,
            updated_at_ms: upd.now_ms,
            ops: 1,
        },
    );
    Ok(true)
}

fn stage_chunk_done_from_overlay(
    pending: &mut HashMap<TransferId, PendingBitmap>,
    overlay: &OverlayMap,
    upd: ChunkDoneUpdate,
    db_error: StorageError,
) -> Result<bool, StorageError> {
    let Some((bitmap, part_header_crc32, checks)) = overlay.read().ok().and_then(|entries| {
        entries.get(&upd.task_id).map(|entry| {
            if entry.bitmap.total_size() != upd.total_size {
                let mut bitmap = ChunkBitmap::new(upd.total_size);
                bitmap.mark_range_done(upd.offset, upd.len);
                return (
                    bitmap,
                    upd.part_header_crc32,
                    upd.check().into_iter().collect(),
                );
            }
            // The overlay may already include writes still queued behind
            // this command. Persist their checks in the same transaction.
            (
                entry.bitmap.clone(),
                entry.part_header_crc32,
                entry.checks.iter().flatten().copied().collect(),
            )
        })
    }) else {
        return Err(db_error);
    };
    pending.insert(
        upd.task_id,
        PendingBitmap {
            bitmap,
            checks,
            part_header_crc32,
            updated_at_ms: upd.now_ms,
            // Only this command has been consumed from the writer queue.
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
    let mut flushed: u64 = 0;
    for (task_id, entry) in pending.iter() {
        let task_id_str = task_id.to_string();
        let db_total_size: Option<i64> = tx
            .prepare_cached("SELECT total_size FROM tasks WHERE id = ?1;")?
            .query_row(params![&task_id_str], |row| row.get(0))
            .optional()?;
        let Some(db_total_size) = db_total_size else {
            tracing::warn!(%task_id, "dropping pending chunk bitmap for deleted/missing task");
            continue;
        };
        // An entry SQLite cannot store never becomes storable, so it is discarded: keeping it
        // pending would fail every retry and every write queued behind it.
        let discard = |err: StorageError| {
            tracing::error!(%task_id, error = %err, "discarding chunk bitmap update SQLite cannot store");
        };
        let sizes = u64_to_i64(entry.bitmap.total_size(), "total_size").and_then(|total| {
            Ok((
                total,
                u64_to_i64(entry.bitmap.completed_bytes(), "completed_bytes")?,
            ))
        });
        let (total_i64, done_i64) = match sizes {
            Ok(sizes) => sizes,
            Err(err) => {
                discard(err);
                continue;
            }
        };

        let sp = tx.savepoint()?;
        let res = sp
            .prepare_cached(super::CHUNK_BITMAP_UPSERT_SQL)?
            .execute(params![
                &task_id_str,
                total_i64,
                done_i64,
                entry.bitmap.to_compact_bytes(),
                entry.part_header_crc32.map(i64::from),
                entry.updated_at_ms
            ])
            .and_then(|_| {
                if db_total_size != total_i64 {
                    sp.prepare_cached(
                        "UPDATE tasks SET total_size = ?1, updated_at_ms = ?2 WHERE id = ?3;",
                    )?
                    .execute(params![
                        total_i64,
                        entry.updated_at_ms,
                        &task_id_str
                    ])?;
                }
                crate::chunk_checks::save(&sp, *task_id, &entry.checks, entry.updated_at_ms)
            });
        match res {
            Ok(()) => {
                sp.commit()?;
                flushed += 1;
            }
            // Roll back both the progress and any earlier checksum rows for this task.
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
                sp.finish()?;
                discard(e.into());
            }
            Err(e) => return Err(e.into()),
        }
    }

    // Every entry leaves `pending` below, so each one settles its overlay ops.
    let seq_guard = SeqGuard::begin(&cfg.flush_seq);
    tx.commit()?;
    for (task_id, entry) in pending.iter() {
        decrement_or_remove_overlay(&cfg.overlay, *task_id, entry.ops);
    }
    drop(seq_guard);

    pending.clear();
    *pending_ops = 0;
    if flushed > 0 {
        cfg.metrics
            .total_bitmap_flushes
            .fetch_add(flushed, Ordering::Relaxed);
        cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
    }
    enforce_sidecar_permissions_or_warn(&cfg.db_path, sidecar_ready);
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

    #[test]
    fn checkpoint_truncate_skips_success_metrics_when_busy() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("tdln.sqlite");
        let writer =
            crate::migrations::open_writer_connection(&db_path, 100, None).expect("open writer");
        writer
            .execute_batch("CREATE TABLE sample(value INTEGER); INSERT INTO sample VALUES (1);")
            .expect("seed");
        let reader =
            crate::migrations::open_reader_connection(&db_path, None).expect("open reader");
        reader
            .execute_batch("BEGIN; SELECT * FROM sample;")
            .expect("pin read snapshot");
        let cfg = WriterConfig {
            db_path: db_path.clone(),
            flush_interval: Duration::from_millis(20),
            flush_batch_size: 16,
            overlay: Arc::new(RwLock::new(HashMap::new())),
            flush_seq: Arc::new(AtomicU64::new(0)),
            metrics: Arc::new(AtomicMetrics::default()),
        };
        let mut sidecar_ready = false;

        checkpoint_truncate_impl(&writer, &cfg, &mut sidecar_ready)
            .expect("busy checkpoint is best-effort during concurrent shutdown");
        assert_eq!(cfg.metrics.wal_checkpoint_count.load(Ordering::Relaxed), 0);
        assert!(!sidecar_ready);

        reader.execute_batch("ROLLBACK;").expect("release snapshot");
        checkpoint_truncate_impl(&writer, &cfg, &mut sidecar_ready).expect("checkpoint");
        assert_eq!(cfg.metrics.wal_checkpoint_count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn writer_actor_stages_overlay_progress_over_corrupt_sqlite_bitmap() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("tdln.sqlite");
        let conn = crate::migrations::open_writer_connection(&db_path, 100, None).expect("open");
        let task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
        let overlay: OverlayMap = Arc::new(RwLock::new(HashMap::new()));
        let flush_seq = Arc::new(AtomicU64::new(0));
        let metrics = Arc::new(AtomicMetrics::default());
        upsert_task_tx(&mut { conn }, &task, None, &overlay, &flush_seq).expect("seed task");

        let writer_conn =
            crate::migrations::open_writer_connection(&db_path, 101, None).expect("reopen");
        writer_conn
            .execute(
                "UPDATE chunk_bitmaps SET compact_ranges = X'FF' WHERE task_id = ?1;",
                params![task.id.to_string()],
            )
            .expect("corrupt bitmap");

        let chunk = |offset, byte| ChunkDoneUpdate {
            task_id: task.id,
            total_size: 8192,
            offset,
            len: 4096,
            chunk_crc32: Some(crc32fast::hash(&[byte; 4096])),
            part_header_crc32: None,
            now_ms: 200,
        };
        let first = chunk(0, 1);
        let second = chunk(4096, 2);
        {
            let mut guard = overlay.write().expect("overlay write lock");
            let mut entry = crate::writer::OverlayEntry {
                checks: Default::default(),
                bitmap: ChunkBitmap::new(8192),
                part_header_crc32: None,
            };
            entry.mark(&first);
            entry.mark(&second);
            guard.insert(task.id, entry);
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

        tx.send(WriteCommand::MarkChunkDone(first))
            .await
            .expect("send first mark");
        let (reply, done_rx) = oneshot::channel();
        tx.send(WriteCommand::Flush { reply })
            .await
            .expect("send flush");
        done_rx.await.expect("reply").expect("flush first mark");
        assert_eq!(overlay.read().expect("overlay")[&task.id].checks.len(), 1);

        // A fresh reader has no overlay. Damage the second chunk before its
        // own writer command has run, leaving the first chunk intact.
        let part = tmp.path().join("file.part");
        std::fs::write(&part, [1; 8192]).expect("damaged part");
        let reopened = crate::StorageHandle::open_in_dir(tmp.path())
            .await
            .expect("storage");
        let bitmap = reopened
            .get_resume_bitmap(task.id)
            .await
            .expect("load bitmap")
            .expect("bitmap row");
        assert_eq!(bitmap.completed_bytes(), 8192);
        let verified = reopened
            .verify_download_chunks(task.id, part, bitmap)
            .await
            .expect("validate recovered bytes");
        assert_eq!(verified.completed_bytes(), 4096);
        assert!(verified.contains_range(0, 4096));
        reopened.shutdown().await.expect("shutdown");

        tx.send(WriteCommand::MarkChunkDone(second))
            .await
            .expect("send second mark");
        let (reply, done_rx) = oneshot::channel();
        tx.send(WriteCommand::Shutdown { reply })
            .await
            .expect("send shutdown");
        done_rx.await.expect("reply").expect("shutdown ok");
        join.await.expect("actor join");
        assert!(overlay.read().expect("overlay read lock").is_empty());
    }
}
