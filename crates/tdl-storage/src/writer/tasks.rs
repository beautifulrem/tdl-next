use std::sync::atomic::AtomicU64;

use rusqlite::{Connection, params};
use tdl_core::{Namespace, TransferId, TransferState, TransferTask};

use super::{OverlayMap, SeqGuard};
use crate::error::StorageError;
use crate::models::{
    TransferHistoryEntry, transfer_kind_to_str, transfer_state_to_str, u64_to_i64,
};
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

pub(super) fn ensure_namespace_tx(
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

pub(super) fn upsert_task_tx(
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

pub(super) fn update_task_state_tx(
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

pub(super) fn delete_task_tx(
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

pub(super) fn reset_bitmap_tx(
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

pub(super) fn record_history_tx(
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
