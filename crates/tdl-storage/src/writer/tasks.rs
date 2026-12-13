use std::sync::atomic::AtomicU64;

use rusqlite::{Connection, OptionalExtension, params};
use tdl_core::{MediaDescriptor, Namespace, TransferId, TransferKind, TransferState, TransferTask};

use super::{OverlayMap, SeqGuard, with_immediate_tx};
use crate::error::StorageError;
use crate::models::{
    TaskClaimOutcome, TaskClaimPrecondition, TaskClaimSpec, TaskStateUpdateOutcome, u64_to_i64,
};
use crate::path_codec::encode_path;
use crate::queries::load_task_row;

pub(super) fn ensure_namespace_in_tx(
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

fn upsert_task_and_bitmap_in_tx(
    tx: &Connection,
    task: &TransferTask,
    part_header_crc32: Option<u32>,
) -> Result<(), StorageError> {
    let media_json = task
        .media
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| StorageError::Sqlite(format!("serialize media_json: {e}")))?;
    let dest_str = task.destination.as_ref().map(|p| encode_path(p));
    let staging_str = task.staging_path.as_ref().map(|p| encode_path(p));
    let total_size_i64 = u64_to_i64(task.bitmap.total_size(), "total_size")?;
    let completed_i64 = u64_to_i64(task.bitmap.completed_bytes(), "completed_bytes")?;
    let compact = task.bitmap.to_compact_bytes();
    if task.kind == TransferKind::Download && (completed_i64 == 0 || task.state.is_terminal()) {
        crate::chunk_checks::clear(tx, task.id)?;
    }

    ensure_namespace_in_tx(tx, &task.namespace, "builtin", None, 2, task.created_at_ms)?;

    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO tasks (
                 id, namespace, kind, state, total_size, media_json,
                 destination, staging_path, created_at_ms, updated_at_ms, rate_limit_until_ms,
                 attempt, last_error
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
                 namespace = excluded.namespace,
                 kind = excluded.kind,
                 state = excluded.state,
                 total_size = excluded.total_size,
                 media_json = excluded.media_json,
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
            task.kind.as_str(),
            task.state.as_str(),
            total_size_i64,
            media_json,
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
        let mut stmt = tx.prepare_cached(super::CHUNK_BITMAP_UPSERT_SQL)?;
        stmt.execute(params![
            task.id.to_string(),
            total_size_i64,
            completed_i64,
            compact,
            part_header_crc32.map(i64::from),
            task.updated_at_ms,
        ])?;
    }

    Ok(())
}

pub(crate) fn upsert_task_tx(
    conn: &mut Connection,
    task: &TransferTask,
    part_header_crc32: Option<u32>,
    overlay: &OverlayMap,
    flush_seq: &AtomicU64,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    upsert_task_and_bitmap_in_tx(&tx, task, part_header_crc32)?;

    let _seq_guard = SeqGuard::begin(flush_seq);
    tx.commit()?;

    {
        let mut guard = overlay.write().unwrap_or_else(|p| p.into_inner());
        guard.remove(&task.id);
    }
    Ok(())
}

// The creation time is stable across restarts because it also orders the
// queue. Keep the current run's clock in the same transaction as its claim.
fn record_run_start(tx: &Connection, id: TransferId, now_ms: i64) -> Result<(), StorageError> {
    tx.prepare_cached(
        "INSERT OR REPLACE INTO app_metadata (key, value_json, updated_at_ms)
         VALUES ('task_started:' || ?1, CAST(?2 AS TEXT), ?2);",
    )?
    .execute(params![id.to_string(), now_ms])?;
    Ok(())
}

// The value is the start time. Freeze the timer row's timestamp when
// work stops, independently of later bitmap repairs or queue changes.
fn record_run_stop(tx: &Connection, task: &TransferTask) -> Result<(), StorageError> {
    tx.prepare_cached(
        "INSERT INTO app_metadata (key, value_json, updated_at_ms)
         VALUES ('task_started:' || ?1, CAST(?2 AS TEXT), ?3)
         ON CONFLICT(key) DO UPDATE SET updated_at_ms = excluded.updated_at_ms;",
    )?
    .execute(params![
        task.id.to_string(),
        task.created_at_ms,
        task.updated_at_ms
    ])?;
    Ok(())
}

fn finish_run_duration(
    tx: &Connection,
    task: &TransferTask,
    previous: TransferState,
    previous_update_ms: i64,
) -> Result<i64, StorageError> {
    let recorded = tx
        .prepare_cached(
            "DELETE FROM app_metadata WHERE key = 'task_started:' || ?1
             RETURNING CAST(value_json AS INTEGER), updated_at_ms;",
        )?
        .query_row([task.id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let (start, stop) = recorded.unwrap_or((task.created_at_ms, previous_update_ms));
    let end = match previous {
        // A failed run already has a history entry. Merely queuing it
        // again does not start another run.
        TransferState::Failed => return Ok(0),
        TransferState::Queued if recorded.is_none() => return Ok(0),
        TransferState::Paused | TransferState::Queued => stop.min(task.updated_at_ms),
        _ => task.updated_at_ms,
    };
    Ok(end.saturating_sub(start).max(0))
}

/// Atomically validates ownership/active/terminal preconditions, transitions `spec.task` into
/// [`TransferState::Running`], upserts `tasks` + `chunk_bitmaps` (and any `metadata_update`),
/// and commits inside a single `BEGIN IMMEDIATE` transaction so concurrent processes cannot
/// both claim the same transfer ID or clobber a live `Running` row.
pub(crate) fn claim_task_running_tx(
    conn: &mut Connection,
    spec: TaskClaimSpec,
    overlay: &OverlayMap,
    flush_seq: &AtomicU64,
) -> Result<TaskClaimOutcome, StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let existing = load_task_row(&tx, spec.task.id)?;

    let (prev_state, mut claimed) = match existing {
        Some(existing) => {
            if existing.kind != spec.task.kind || existing.namespace != spec.task.namespace {
                return Ok(TaskClaimOutcome::WrongOwner);
            }
            if existing.state.is_active() {
                return Ok(TaskClaimOutcome::AlreadyActive);
            }
            if !spec.restart && existing.state.is_terminal() {
                return Ok(TaskClaimOutcome::Terminal(existing.state));
            }
            if !spec.restart {
                match spec.precondition {
                    TaskClaimPrecondition::Any => {}
                    TaskClaimPrecondition::Absent => return Ok(TaskClaimOutcome::Stale),
                    TaskClaimPrecondition::Matches {
                        state,
                        attempt,
                        updated_at_ms,
                    } if existing.state != state
                        || existing.attempt != attempt
                        || existing.updated_at_ms != updated_at_ms =>
                    {
                        return Ok(TaskClaimOutcome::Stale);
                    }
                    TaskClaimPrecondition::Matches { .. } => {}
                }
            }
            let mut task = spec.task;
            task.created_at_ms = existing.created_at_ms;
            if spec.restart {
                task.state = TransferState::Queued;
                task.transition_to(TransferState::Running, spec.now_ms)?;
                (TransferState::Queued, task)
            } else {
                let prev = existing.state;
                task.attempt = existing.attempt;
                task.state = prev;
                if prev == TransferState::Failed {
                    task.transition_to(TransferState::Queued, spec.now_ms)?;
                }
                task.transition_to(TransferState::Running, spec.now_ms)?;
                (prev, task)
            }
        }
        None => {
            if !spec.restart && matches!(spec.precondition, TaskClaimPrecondition::Matches { .. }) {
                return Ok(TaskClaimOutcome::Stale);
            }
            let mut task = spec.task;
            task.state = TransferState::Queued;
            task.transition_to(TransferState::Running, spec.now_ms)?;
            (TransferState::Queued, task)
        }
    };

    claimed.last_error = None;
    upsert_task_and_bitmap_in_tx(&tx, &claimed, spec.part_header_crc32)?;
    record_run_start(&tx, claimed.id, spec.now_ms)?;

    if let Some((key, val_opt)) = spec.metadata_update {
        match val_opt {
            Some(val) => {
                tx.prepare_cached(
                    "INSERT INTO app_metadata (key, value_json, updated_at_ms)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                         value_json = excluded.value_json,
                         updated_at_ms = excluded.updated_at_ms;",
                )?
                .execute(params![key, val, spec.now_ms])?;
            }
            None => {
                tx.prepare_cached("DELETE FROM app_metadata WHERE key = ?1;")?
                    .execute(params![key])?;
            }
        }
    }

    let _seq_guard = SeqGuard::begin(flush_seq);
    tx.commit()?;

    {
        let mut guard = overlay.write().unwrap_or_else(|p| p.into_inner());
        guard.remove(&claimed.id);
    }
    Ok(TaskClaimOutcome::Claimed {
        prev_state,
        task: Box::new(claimed),
    })
}

fn apply_task_state_transition_in_tx(
    tx: &rusqlite::Transaction<'_>,
    mut task: TransferTask,
    via: &[TransferState],
    next: TransferState,
    last_error: Option<String>,
    rate_limit_until_ms: Option<i64>,
    now_ms: i64,
) -> Result<TransferTask, StorageError> {
    let previous = task.state;
    let previous_update_ms = task.updated_at_ms;
    for &hop in via.iter().chain([&next]) {
        task.transition_to(hop, now_ms)?;
    }
    // A rate-limit wait belongs to the same run. Only a new start or
    // resume from an inactive state resets the clock.
    if !previous.is_active() && task.state.is_active() {
        record_run_start(tx, task.id, now_ms)?;
    } else if previous.is_active() && matches!(next, TransferState::Paused | TransferState::Queued)
    {
        record_run_stop(tx, &task)?;
    }
    if next == TransferState::WaitingRateLimit {
        task.rate_limit_until_ms = rate_limit_until_ms;
    }
    if let Some(err) = last_error {
        task.last_error = Some(err);
    } else if matches!(
        next,
        TransferState::Queued | TransferState::Running | TransferState::Completed
    ) {
        task.last_error = None;
    }

    tx.prepare_cached(
        "UPDATE tasks
         SET state = ?1,
             updated_at_ms = ?2,
             rate_limit_until_ms = ?3,
             attempt = ?4,
             last_error = ?5
         WHERE id = ?6;",
    )?
    .execute(params![
        task.state.as_str(),
        task.updated_at_ms,
        task.rate_limit_until_ms,
        i64::from(task.attempt),
        task.last_error,
        task.id.to_string(),
    ])?;

    if task.state.is_terminal() || task.state == TransferState::Failed {
        let total_bytes = u64_to_i64(task.bitmap.total_size(), "total_size")?;
        let duration_ms = finish_run_duration(tx, &task, previous, previous_update_ms)?;
        let dest_str = task.destination.as_ref().map(|p| encode_path(p));
        tx.prepare_cached(super::TRANSFER_HISTORY_INSERT_SQL)?
            .execute(params![
                task.id.to_string(),
                task.namespace.as_str(),
                task.kind.as_str(),
                task.state.as_str(),
                dest_str,
                total_bytes,
                duration_ms,
                task.updated_at_ms,
                task.last_error,
            ])?;
    }
    if task.kind == TransferKind::Upload && task.state.is_terminal() {
        tx.prepare_cached("DELETE FROM app_metadata WHERE key = ?1;")?
            .execute(params![format!("upload_state:{}", task.id)])?;
    }
    if task.kind == TransferKind::Download && task.state.is_terminal() {
        crate::chunk_checks::clear(tx, task.id)?;
        tx.prepare_cached("DELETE FROM app_metadata WHERE key = ?1;")?
            .execute(params![format!("download_rewrite:{}", task.id)])?;
    }
    Ok(task)
}

/// Moves a task through each state in `via` and then to `next`, validating every hop, and stores
/// only the result. `last_error`, `rate_limit_until_ms` and the history row concern `next` alone.
pub(crate) fn update_task_state_tx(
    conn: &mut Connection,
    id: TransferId,
    via: &[TransferState],
    next: TransferState,
    last_error: Option<String>,
    rate_limit_until_ms: Option<i64>,
    now_ms: i64,
) -> Result<TransferTask, StorageError> {
    with_immediate_tx(conn, |tx| {
        let task = load_task_row(tx, id)?
            .ok_or_else(|| StorageError::Sqlite(format!("task '{id}' not found")))?;
        apply_task_state_transition_in_tx(
            tx,
            task,
            via,
            next,
            last_error,
            rate_limit_until_ms,
            now_ms,
        )
    })
}

/// Like [`update_task_state_tx`], but checks `task.state == expected_from` inside `BEGIN IMMEDIATE`
/// and returns [`TaskStateUpdateOutcome::StateMismatch`] without mutating if the row changed.
#[expect(
    clippy::too_many_arguments,
    reason = "internal writer transaction helper mirroring update_task_state_if parameters"
)]
pub(crate) fn update_task_state_if_tx(
    conn: &mut Connection,
    id: TransferId,
    expected_from: TransferState,
    via: &[TransferState],
    next: TransferState,
    last_error: Option<String>,
    rate_limit_until_ms: Option<i64>,
    now_ms: i64,
) -> Result<TaskStateUpdateOutcome, StorageError> {
    with_immediate_tx(conn, |tx| {
        let task = load_task_row(tx, id)?
            .ok_or_else(|| StorageError::Sqlite(format!("task '{id}' not found")))?;
        if task.state != expected_from {
            return Ok(TaskStateUpdateOutcome::StateMismatch(task.state));
        }
        let updated = apply_task_state_transition_in_tx(
            tx,
            task,
            via,
            next,
            last_error,
            rate_limit_until_ms,
            now_ms,
        )?;
        Ok(TaskStateUpdateOutcome::Updated(Box::new(updated)))
    })
}

/// Replaces a task's media descriptor and total size, and its `.part` header CRC-32 when one is
/// given, without touching its state or retry bookkeeping. When `total_size` changes, the chunk
/// bitmap is reset to match the new size atomically; otherwise existing progress is preserved.
/// A missing task is not an error: there is nothing to update.
#[expect(
    clippy::too_many_arguments,
    reason = "internal writer transaction helper taking connection, task update fields, and overlay sync primitives"
)]
pub(crate) fn update_task_media_tx(
    conn: &mut Connection,
    id: TransferId,
    media: &MediaDescriptor,
    total_size: u64,
    part_header_crc32: Option<u32>,
    now_ms: i64,
    overlay: &OverlayMap,
    flush_seq: &AtomicU64,
) -> Result<(), StorageError> {
    let id_str = id.to_string();
    let media_json = serde_json::to_string(media)
        .map_err(|e| StorageError::Sqlite(format!("serialize media_json: {e}")))?;
    let total_size_i64 = u64_to_i64(total_size, "total_size")?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let updated = tx
        .prepare_cached(
            "UPDATE tasks SET media_json = ?1, total_size = ?2, updated_at_ms = ?3 WHERE id = ?4;",
        )?
        .execute(params![media_json, total_size_i64, now_ms, &id_str])?;
    let mut cleared_overlay = false;
    if updated > 0 {
        let existing_size: Option<i64> = tx
            .prepare_cached("SELECT total_size FROM chunk_bitmaps WHERE task_id = ?1;")?
            .query_row(params![&id_str], |row| row.get(0))
            .optional()?;
        if existing_size != Some(total_size_i64) {
            crate::chunk_checks::clear(&tx, id)?;
            tx.prepare_cached(
                "UPDATE chunk_bitmaps
                 SET total_size = ?1,
                     completed_bytes = 0,
                     compact_ranges = ?2,
                     part_header_crc32 = ?3,
                     updated_at_ms = ?4
                 WHERE task_id = ?5;",
            )?
            .execute(params![
                total_size_i64,
                Vec::<u8>::new(),
                part_header_crc32.map(i64::from),
                now_ms,
                &id_str
            ])?;
            cleared_overlay = true;
        } else if let Some(crc) = part_header_crc32 {
            tx.prepare_cached(
                "UPDATE chunk_bitmaps SET part_header_crc32 = ?1, updated_at_ms = ?2 WHERE task_id = ?3;",
            )?
            .execute(params![i64::from(crc), now_ms, &id_str])?;
        }
    }
    let _seq_guard = cleared_overlay.then(|| SeqGuard::begin(flush_seq));
    tx.commit()?;
    if cleared_overlay {
        let mut guard = overlay.write().unwrap_or_else(|p| p.into_inner());
        guard.remove(&id);
    }
    Ok(())
}

pub(crate) fn reset_bitmap_tx(
    conn: &mut Connection,
    task_id: TransferId,
    total_size: u64,
    now_ms: i64,
    overlay: &OverlayMap,
    flush_seq: &AtomicU64,
) -> Result<(), StorageError> {
    let task_id_str = task_id.to_string();
    let total_i64 = u64_to_i64(total_size, "total_size")?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::chunk_checks::clear(&tx, task_id)?;
    tx.prepare_cached("UPDATE tasks SET total_size = ?1, updated_at_ms = ?2 WHERE id = ?3;")?
        .execute(params![total_i64, now_ms, &task_id_str])?;
    tx.prepare_cached(
        "UPDATE chunk_bitmaps
         SET total_size = ?1,
             completed_bytes = 0,
             compact_ranges = ?2,
             part_header_crc32 = NULL,
             updated_at_ms = ?3
         WHERE task_id = ?4;",
    )?
    .execute(params![total_i64, Vec::<u8>::new(), now_ms, &task_id_str])?;
    let _seq_guard = SeqGuard::begin(flush_seq);
    tx.commit()?;
    let mut guard = overlay.write().unwrap_or_else(|p| p.into_inner());
    guard.remove(&task_id);
    Ok(())
}

/// Updates only a task's `destination` (and optionally resets its chunk bitmap), preserving
/// `media_json`, `attempt`, `state`, and (when `!reset_bitmap`) `part_header_crc32`.
pub(crate) fn update_task_destination_tx(
    conn: &mut Connection,
    task_id: TransferId,
    destination: Option<&std::path::Path>,
    reset_bitmap: bool,
    now_ms: i64,
    overlay: &OverlayMap,
    flush_seq: &AtomicU64,
) -> Result<(), StorageError> {
    let task_id_str = task_id.to_string();
    let dest_str = destination.map(encode_path);
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.prepare_cached("UPDATE tasks SET destination = ?1, updated_at_ms = ?2 WHERE id = ?3;")?
        .execute(params![dest_str, now_ms, &task_id_str])?;
    if reset_bitmap {
        crate::chunk_checks::clear(&tx, task_id)?;
        tx.prepare_cached(
            "UPDATE chunk_bitmaps
             SET completed_bytes = 0,
                 compact_ranges = ?1,
                 part_header_crc32 = NULL,
                 updated_at_ms = ?2
             WHERE task_id = ?3;",
        )?
        .execute(params![Vec::<u8>::new(), now_ms, &task_id_str])?;
    }
    let _seq_guard = reset_bitmap.then(|| SeqGuard::begin(flush_seq));
    tx.commit()?;
    if reset_bitmap {
        let mut guard = overlay.write().unwrap_or_else(|p| p.into_inner());
        guard.remove(&task_id);
    }
    Ok(())
}
