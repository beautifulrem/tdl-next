use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, OptionalExtension, params};
use tdl_core::{ChunkBitmap, TransferId};
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};

use super::{ChunkDoneUpdate, OverlayMap, SeqGuard, WriteCommand, WriterConfig, require_one_row};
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
    resized: bool,
}

impl PendingBitmap {
    fn save(
        &self,
        tx: &Connection,
        task_id: TransferId,
        db_total: i64,
        total: i64,
        done: i64,
    ) -> rusqlite::Result<()> {
        let resized = self.resized || db_total != total;
        if resized {
            crate::chunk_checks::clear(tx, task_id)?;
        }
        let id = task_id.to_string();
        tx.prepare_cached(super::CHUNK_BITMAP_UPSERT_SQL)?
            .execute(params![
                id,
                total,
                done,
                self.bitmap.to_compact_bytes(),
                self.part_header_crc32,
                self.updated_at_ms,
                resized,
            ])
            .and_then(require_one_row)?;
        if db_total != total {
            tx.prepare_cached(
                "UPDATE tasks SET total_size = ?1, updated_at_ms = ?2 WHERE id = ?3;",
            )?
            .execute(params![total, self.updated_at_ms, id])
            .and_then(require_one_row)?;
        }
        crate::chunk_checks::save(tx, task_id, &self.checks, self.updated_at_ms)
    }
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
    fn mark_chunk(&mut self, conn: &mut Connection, cfg: &WriterConfig, upd: ChunkDoneUpdate) {
        if self.pending.is_empty() {
            // An interval beyond the clock range has no timed flush; batch and explicit flushes still apply.
            self.flush_deadline = Instant::now().checked_add(cfg.flush_interval);
        }
        let task_id = upd.task_id;
        match stage_chunk_done(conn, &mut self.pending, &cfg.overlay, upd) {
            Ok(true) => {
                self.pending_ops += 1;
                // A failed batch is still pending. Only the timer or an explicit
                // barrier can retry it, not every subsequent chunk.
                if self.pending_ops >= cfg.flush_batch_size && self.consecutive_flush_errors == 0 {
                    let _ = self.flush_and_reschedule(conn, cfg);
                }
            }
            Ok(false) => {}
            Err(e) => {
                decrement_or_remove_overlay(&cfg.overlay, task_id, 1);
                tracing::error!(%task_id, error = %e, "failed staging chunk bitmap update");
            }
        }
    }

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
            WriteCommand::MarkChunkDone(upd) => state.mark_chunk(&mut conn, &cfg, upd),
            WriteCommand::Shutdown { reply } => {
                let res = state
                    .flush_and_reschedule(&mut conn, &cfg)
                    .and_then(|()| checkpoint_truncate_impl(&conn, &cfg, &mut state.sidecar_ready));
                drop(conn);
                let _ = reply.send(res);
                return;
            }
            WriteCommand::Flush { reply } => {
                let res = state.flush_and_reschedule(&mut conn, &cfg).and_then(|()| {
                    maybe_enforce_sidecar_permissions(&cfg.db_path, &mut state.sidecar_ready)
                });
                let _ = reply.send(res);
            }
            WriteCommand::Immediate(job) => {
                let flushed = state.flush_and_reschedule(&mut conn, &cfg);
                job(flushed.map(|()| (&mut conn, &cfg, &mut state.sidecar_ready)));
            }
        }
    }

    if let Err(error) = state.flush_and_reschedule(&mut conn, &cfg) {
        tracing::error!(%error, "writer closed with unsaved progress");
    }
    if let Err(error) = checkpoint_truncate_impl(&conn, &cfg, &mut state.sidecar_ready) {
        tracing::warn!(%error, "final writer checkpoint failed");
    }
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

fn stage_chunk_done(
    conn: &Connection,
    pending: &mut HashMap<TransferId, PendingBitmap>,
    overlay: &OverlayMap,
    upd: ChunkDoneUpdate,
) -> Result<bool, StorageError> {
    use std::collections::hash_map::Entry;
    let entry = match pending.entry(upd.task_id) {
        Entry::Occupied(slot) => slot.into_mut(),
        Entry::Vacant(slot) => {
            match super::tasks::task_exists(conn, upd.task_id) {
                Ok(false) => {
                    tracing::warn!(task_id = %upd.task_id, "dropping chunk bitmap update for missing or deleted task");
                    decrement_or_remove_overlay(overlay, upd.task_id, 1);
                    return Ok(false);
                }
                Err(err) => return stage_chunk_done_from_overlay(pending, overlay, upd, err),
                Ok(true) => {}
            }
            let (bitmap, part_header_crc32) = match load_bitmap_row(conn, upd.task_id) {
                Ok(Some(row)) => row,
                Ok(None) => (ChunkBitmap::new(upd.total_size), None),
                Err(err) => return stage_chunk_done_from_overlay(pending, overlay, upd, err),
            };
            slot.insert(PendingBitmap {
                bitmap,
                checks: Vec::new(),
                part_header_crc32,
                updated_at_ms: upd.now_ms,
                ops: 0,
                resized: false,
            })
        }
    };
    if upd.apply(&mut entry.bitmap, &mut entry.part_header_crc32) {
        entry.resized = true;
        entry.checks.clear();
    }
    entry.checks.extend(upd.check());
    entry.updated_at_ms = upd.now_ms;
    entry.ops += 1;
    Ok(true)
}

fn stage_chunk_done_from_overlay(
    pending: &mut HashMap<TransferId, PendingBitmap>,
    overlay: &OverlayMap,
    upd: ChunkDoneUpdate,
    db_error: StorageError,
) -> Result<bool, StorageError> {
    let Ok(guard) = overlay.read() else {
        return Err(db_error);
    };
    let entry = guard.get(&upd.task_id).ok_or(db_error)?;
    let resized = entry.bitmap.total_size() != upd.total_size;
    let (bitmap, part_header_crc32, checks) = if resized {
        let mut bitmap = ChunkBitmap::new(upd.total_size);
        bitmap.mark_range_done(upd.offset, upd.len);
        (
            bitmap,
            upd.part_header_crc32,
            upd.check().into_iter().collect(),
        )
    } else {
        // The overlay may include later commands. Persist their checks together.
        (
            entry.bitmap.clone(),
            entry.part_header_crc32,
            entry.checks.iter().flatten().copied().collect(),
        )
    };
    drop(guard);
    pending.insert(
        upd.task_id,
        PendingBitmap {
            bitmap,
            checks,
            part_header_crc32,
            updated_at_ms: upd.now_ms,
            // Only this command has been consumed from the writer queue.
            ops: 1,
            resized,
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
        match entry.save(&sp, *task_id, db_total_size, total_i64, done_i64) {
            Ok(()) => {
                sp.commit()?;
                flushed += 1;
            }
            // Roll back both the progress and any earlier checksum rows for this task.
            Err(e)
                if matches!(e, rusqlite::Error::StatementChangedRows(_))
                    || e.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) =>
            {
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

    fn writer_config(db_path: std::path::PathBuf) -> WriterConfig {
        WriterConfig {
            db_path,
            flush_interval: Duration::from_millis(20),
            flush_batch_size: 16,
            overlay: Arc::new(RwLock::new(HashMap::new())),
            flush_seq: Arc::new(AtomicU64::new(0)),
            metrics: Arc::new(AtomicMetrics::default()),
        }
    }

    #[test]
    fn new_chunks_respect_flush_backoff_but_an_explicit_flush_can_retry_now() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = writer_config(tmp.path().join("tdln.sqlite"));
        cfg.flush_batch_size = 1;
        cfg.flush_interval = Duration::from_secs(2);
        let mut conn =
            crate::migrations::open_writer_connection(&cfg.db_path, 100, None).expect("open");
        let task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
        upsert_task_tx(&mut conn, &task, None, &[], &cfg).expect("seed task");
        let chunk = |offset| ChunkDoneUpdate {
            task_id: task.id,
            total_size: 8192,
            offset,
            len: 4096,
            chunk_crc32: None,
            part_header_crc32: None,
            now_ms: 200,
        };
        let mut state = WriterState::default();

        conn.execute_batch("PRAGMA query_only = ON")
            .expect("stop writes");
        state.mark_chunk(&mut conn, &cfg, chunk(0));
        assert_eq!(state.consecutive_flush_errors, 1);
        let retry_at = state.flush_deadline.expect("retry scheduled");
        state.mark_chunk(&mut conn, &cfg, chunk(4096));
        assert_eq!(state.consecutive_flush_errors, 1);
        assert_eq!(state.flush_deadline, Some(retry_at));
        assert_eq!(state.pending_ops, 2);

        conn.execute_batch("PRAGMA query_only = OFF")
            .expect("resume writes");
        state.flush_and_reschedule(&mut conn, &cfg).expect("flush");
        assert_eq!(state.consecutive_flush_errors, 0);
        assert!(state.flush_deadline.is_none());
        let (bitmap, _) = load_bitmap_row(&conn, task.id)
            .expect("query")
            .expect("bitmap");
        assert_eq!(bitmap.completed_bytes(), 8192);
    }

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
        let cfg = writer_config(db_path);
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
        let cfg = writer_config(db_path.clone());
        let overlay = Arc::clone(&cfg.overlay);
        upsert_task_tx(&mut { conn }, &task, None, &[], &cfg).expect("seed task");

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
