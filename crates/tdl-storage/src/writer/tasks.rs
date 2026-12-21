use rusqlite::{Connection, OptionalExtension, params};
use tdl_core::{MediaDescriptor, Namespace, TransferId, TransferKind, TransferState, TransferTask};

use super::{SeqGuard, WriterConfig, require_one_row};
use crate::error::StorageError;
use crate::models::{TaskClaimOutcome, TaskClaimPrecondition, TaskClaimSpec, u64_to_i64};
use crate::path_codec::{CHECKED_STAGING, encode_path};
use crate::queries::{load_task_row, query_app_metadata};

pub(super) fn task_exists(conn: &Connection, id: TransferId) -> Result<bool, StorageError> {
    Ok(conn
        .prepare_cached("SELECT 1 FROM tasks WHERE id = ?1")?
        .exists([id.to_string()])?)
}

// Late updates can race deletion. A skipped write to an existing task is an error.
fn confirm_missing_task(tx: &Connection, id: TransferId) -> Result<(), StorageError> {
    if task_exists(tx, id)? {
        return Err(StorageError::Sqlite(format!("task {id} was not updated")));
    }
    Ok(())
}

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

fn bitmap_has_size(tx: &Connection, id: &str, total: i64) -> rusqlite::Result<bool> {
    tx.prepare_cached("SELECT 1 FROM chunk_bitmaps WHERE task_id = ?1 AND total_size = ?2")?
        .exists(params![id, total])
}

fn upsert_task_and_bitmap_in_tx(
    tx: &Connection,
    task: &TransferTask,
    part_header_crc32: Option<u32>,
    checked: bool,
) -> Result<(), StorageError> {
    let media_json = task
        .media
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| StorageError::Sqlite(format!("serialize media_json: {e}")))?;
    let dest_str = task.destination.as_ref().map(|p| encode_path(p));
    let staging_prefix = if checked { CHECKED_STAGING } else { "" };
    let staging_str = task.staging_path.as_ref().map(|p| encode_path(p));
    let total_size_i64 = u64_to_i64(task.bitmap.total_size(), "total_size")?;
    let completed_i64 = u64_to_i64(task.bitmap.completed_bytes(), "completed_bytes")?;
    let compact = task.bitmap.to_compact_bytes();
    let id = task.id.to_string();
    if task.kind == TransferKind::Download {
        let reuse_checks = completed_i64 > 0
            && !task.state.is_terminal()
            && bitmap_has_size(tx, &id, total_size_i64)?;
        if !reuse_checks {
            crate::chunk_checks::clear(tx, task.id)?;
        }
    }

    ensure_namespace_in_tx(tx, &task.namespace, "builtin", None, 2, task.created_at_ms)?;

    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO tasks (
                 id, namespace, kind, state, total_size, media_json,
                 destination, staging_path, created_at_ms, updated_at_ms, rate_limit_until_ms,
                 attempt, last_error
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 || ?9, ?10, ?11, ?12, ?13, ?14)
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
            id,
            task.namespace.as_str(),
            task.kind.as_str(),
            task.state.as_str(),
            total_size_i64,
            media_json,
            dest_str,
            staging_prefix,
            staging_str,
            task.created_at_ms,
            task.updated_at_ms,
            task.rate_limit_until_ms,
            i64::from(task.attempt),
            task.last_error,
        ])
        .and_then(require_one_row)?;
    }

    {
        let mut stmt = tx.prepare_cached(super::CHUNK_BITMAP_UPSERT_SQL)?;
        stmt.execute(params![
            id,
            total_size_i64,
            completed_i64,
            compact,
            part_header_crc32.map(i64::from),
            task.updated_at_ms,
            false,
        ])
        .and_then(require_one_row)?;
    }

    Ok(())
}

// A reader may see the old overlay or the committed bitmap, never both
// from different generations. Failed commits keep the overlay intact.
fn commit_task(
    tx: rusqlite::Transaction<'_>,
    cfg: &WriterConfig,
    invalidate: Option<TransferId>,
) -> Result<(), StorageError> {
    let _guard = invalidate.map(|_| SeqGuard::begin(&cfg.flush_seq));
    tx.commit()?;
    if let Some(id) = invalidate {
        cfg.overlay
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
    }
    Ok(())
}

pub(crate) fn upsert_task_tx(
    conn: &mut Connection,
    task: &TransferTask,
    part_header_crc32: Option<u32>,
    cfg: &WriterConfig,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    // Stream finalization rewrites the whole task with a decoded staging path.
    let checked = task.kind == TransferKind::Download
        && task.staging_path.is_some()
        && query_app_metadata(&tx, &TaskClaimSpec::download_policy_key(task.id))?.as_deref()
            == Some(TaskClaimSpec::CHECKED_DOWNLOAD);
    upsert_task_and_bitmap_in_tx(&tx, task, part_header_crc32, checked)?;

    commit_task(tx, cfg, Some(task.id))
}

// The creation time is stable across restarts because it also orders the
// queue. Keep the current run's clock in the same transaction as its claim.
fn record_run_start(tx: &Connection, id: TransferId, now_ms: i64) -> Result<(), StorageError> {
    tx.prepare_cached(
        "INSERT OR REPLACE INTO app_metadata (key, value_json, updated_at_ms)
         VALUES ('task_started:' || ?1, CAST(?2 AS TEXT), ?2);",
    )?
    .execute(params![id.to_string(), now_ms])
    .and_then(require_one_row)?;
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
    ])
    .and_then(require_one_row)?;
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

// Older clients ignore an unfamiliar rewrite policy and overwrite it after
// claiming the task. Their startup reconciliation can also certify a visible
// destination without retrying a failed sync. Both paths must honor the guard.
fn guard_download_claim(
    tx: &Connection,
    key: &str,
    policy: Option<&str>,
    restart: bool,
) -> Result<bool, StorageError> {
    let required = TaskClaimSpec::CHECKED_DOWNLOAD;
    let checked = policy == Some(required);
    if checked {
        tx.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS require_download_plan
             BEFORE UPDATE OF state ON tasks
             WHEN NEW.kind = 'download'
               AND (NEW.state = 'completed' OR
                    (NEW.state = 'running' AND OLD.state IN ('paused', 'failed', 'queued')))
               AND EXISTS (SELECT 1 FROM app_metadata
                           WHERE key = 'download_rewrite:' || OLD.id AND value_json = '{required}')
             BEGIN SELECT RAISE(ABORT, 'Resume with tdln dl --expect-plan FILE'); END;"
        ))?;
    }
    // Only a fresh preflight or an explicit restart can lift the guard. The
    // replacement policy is saved below in the same transaction as the claim.
    if checked || restart {
        tx.execute(
            "DELETE FROM app_metadata WHERE key = ?1 AND value_json = ?2",
            params![key, required],
        )?;
    }
    Ok(checked)
}

/// Atomically validates ownership/active/terminal preconditions, transitions `spec.task` into
/// [`TransferState::Running`], upserts `tasks` + `chunk_bitmaps` (and any `metadata_update`),
/// and commits inside a single `BEGIN IMMEDIATE` transaction so concurrent processes cannot
/// both claim the same transfer ID or clobber a live `Running` row.
pub(crate) fn claim_task_running_tx(
    conn: &mut Connection,
    spec: TaskClaimSpec,
    cfg: &WriterConfig,
) -> Result<TaskClaimOutcome, StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let existing = load_task_row(&tx, spec.task.id)?;

    let mut claimed = spec.task;
    let mut prev_state = TransferState::Queued;
    if let Some(task) = &existing {
        if task.kind != claimed.kind || task.namespace != claimed.namespace {
            return Ok(TaskClaimOutcome::WrongOwner);
        }
        if task.state.is_active() {
            return Ok(TaskClaimOutcome::AlreadyActive);
        }
        claimed.created_at_ms = task.created_at_ms;
        if !spec.restart {
            if task.state.is_terminal() {
                return Ok(TaskClaimOutcome::Terminal(task.state));
            }
            claimed.attempt = task.attempt;
            prev_state = task.state;
        }
    }
    if !spec.restart
        && spec.precondition != TaskClaimPrecondition::Any
        && spec.precondition != TaskClaimPrecondition::for_resume(existing.as_ref())
    {
        return Ok(TaskClaimOutcome::Stale);
    }
    claimed.state = prev_state;
    if prev_state == TransferState::Failed {
        claimed.transition_to(TransferState::Queued, spec.now_ms)?;
    }
    claimed.transition_to(TransferState::Running, spec.now_ms)?;
    claimed.last_error = None;
    let checked = if let (TransferKind::Download, Some((key, policy))) =
        (claimed.kind, &spec.metadata_update)
    {
        guard_download_claim(&tx, key, policy.as_deref(), spec.restart)?
    } else {
        false
    };
    upsert_task_and_bitmap_in_tx(&tx, &claimed, spec.part_header_crc32, checked)?;
    record_run_start(&tx, claimed.id, spec.now_ms)?;

    match spec.metadata_update {
        Some((key, Some(value))) => {
            super::session::upsert_app_metadata_in_tx(&tx, &key, &value, spec.now_ms)?;
        }
        Some((key, None)) => super::delete_app_metadata_tx(&tx, &key)?,
        None => {}
    }

    commit_task(tx, cfg, Some(claimed.id))?;
    Ok(TaskClaimOutcome::Claimed {
        prev_state,
        task: Box::new(claimed),
    })
}

pub(crate) fn transition_task(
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
    // Validate intermediate hops in memory. Reconciliation of an already
    // published file writes Completed directly, without a new Running claim.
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

    // Release the plan guard in this transaction before writing Completed.
    // A failed transition rolls the deletion back along with the task state.
    if task.kind == TransferKind::Download && task.state.is_terminal() {
        crate::chunk_checks::clear(tx, task.id)?;
        super::delete_app_metadata_tx(tx, &TaskClaimSpec::download_policy_key(task.id))?;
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
    ])
    .and_then(require_one_row)?;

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
            ])
            .and_then(require_one_row)?;
    }
    if task.kind == TransferKind::Upload && task.state.is_terminal() {
        super::delete_app_metadata_tx(tx, &format!("upload_state:{}", task.id))?;
    }
    Ok(task)
}

fn reset_progress(
    tx: &Connection,
    id: TransferId,
    total_size: i64,
    crc: Option<u32>,
    now_ms: i64,
) -> Result<(), StorageError> {
    crate::chunk_checks::clear(tx, id)?;
    tx.prepare_cached(super::CHUNK_BITMAP_UPSERT_SQL)?
        .execute(params![
            id.to_string(),
            total_size,
            0,
            &[] as &[u8],
            crc,
            now_ms,
            true,
        ])
        .and_then(require_one_row)?;
    Ok(())
}

/// Apply one filesystem inspection atomically, including run timing, history
/// and any invalidated progress. Ignore results from a superseded snapshot.
pub(crate) fn reconcile_task_tx(
    conn: &mut Connection,
    cfg: &WriterConfig,
    task: TransferTask,
    inspection: crate::reconcile::FsInspection,
    now_ms: i64,
) -> Result<bool, StorageError> {
    use crate::reconcile::FsInspection;
    use TransferState::{Completed, Failed, Paused, Queued, Running};

    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let id = task.id;
    if load_task_row(&tx, id)?.as_ref() != Some(&task) {
        return Ok(false);
    }
    let reset = matches!(
        inspection,
        FsInspection::UnsafePath | FsInspection::ResetBitmap
    );
    let total = task.bitmap.total_size();
    let via: &[TransferState] = match (inspection, task.state) {
        (FsInspection::UnsafePath, Paused) => &[Queued],
        (FsInspection::FinalizedComplete, Failed) => &[Queued, Running],
        (FsInspection::FinalizedComplete, state) if state != Running => &[Running],
        _ => &[],
    };
    let update = match inspection {
        FsInspection::UnsafePath if task.state != Failed => Some((
            Failed,
            Some("unsafe non-regular file at transfer path".into()),
        )),
        FsInspection::FinalizedComplete => Some((Completed, None)),
        _ if task.state.is_active() => {
            Some((Paused, Some("interrupted by unexpected shutdown".into())))
        }
        _ => None,
    };
    if let Some((next, reason)) = update {
        transition_task(&tx, task, via, next, reason, None, now_ms)?;
    } else if reset {
        tx.prepare_cached("UPDATE tasks SET updated_at_ms = ?1 WHERE id = ?2;")?
            .execute(params![now_ms, id.to_string()])
            .and_then(require_one_row)?;
    }
    if reset {
        reset_progress(&tx, id, u64_to_i64(total, "total_size")?, None, now_ms)?;
    }
    commit_task(tx, cfg, reset.then_some(id))?;
    // A published retry can become durable here instead of in its original batch.
    // As in the batch, a stale terminal mapping must not prevent other recovery.
    if matches!(inspection, FsInspection::FinalizedComplete)
        && let Err(err) = conn.execute(
            "DELETE FROM app_metadata WHERE key GLOB 'dl_retry:*' AND value_json = ?1",
            [id.to_string()],
        )
    {
        tracing::warn!(%id, %err, "could not retire reconciled download retry");
    }
    Ok(true)
}

fn write_media(
    tx: &Connection,
    id: &str,
    media: &MediaDescriptor,
    total: i64,
    now_ms: i64,
) -> Result<usize, StorageError> {
    let json = serde_json::to_string(media)
        .map_err(|e| StorageError::Sqlite(format!("serialize media_json: {e}")))?;
    Ok(tx
        .prepare_cached(
            "UPDATE tasks SET media_json = ?1, total_size = ?2, updated_at_ms = ?3 WHERE id = ?4;",
        )?
        .execute(params![json, total, now_ms, id])?)
}

pub(crate) fn update_task_media_tx(
    conn: &mut Connection,
    id: TransferId,
    media: &MediaDescriptor,
    total_size: u64,
    part_header_crc32: Option<u32>,
    now_ms: i64,
    cfg: &WriterConfig,
) -> Result<(), StorageError> {
    let total = u64_to_i64(total_size, "total_size")?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let id_str = id.to_string();
    if write_media(&tx, &id_str, media, total, now_ms)? == 0 {
        return confirm_missing_task(&tx, id);
    }
    let reset = !bitmap_has_size(&tx, &id_str, total)?;
    if reset {
        reset_progress(&tx, id, total, part_header_crc32, now_ms)?;
    } else if let Some(crc) = part_header_crc32 {
        tx.prepare_cached(
            "UPDATE chunk_bitmaps SET part_header_crc32 = ?1, updated_at_ms = ?2 WHERE task_id = ?3;",
        )?
        .execute(params![crc, now_ms, id_str]).and_then(require_one_row)?;
    }
    commit_task(tx, cfg, reset.then_some(id))
}

pub(crate) fn reset_bitmap_tx(
    conn: &mut Connection,
    task_id: TransferId,
    total_size: u64,
    replacement: Option<&MediaDescriptor>,
    now_ms: i64,
    cfg: &WriterConfig,
) -> Result<(), StorageError> {
    let total = u64_to_i64(total_size, "total_size")?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some(media) = replacement {
        require_one_row(write_media(
            &tx,
            &task_id.to_string(),
            media,
            total,
            now_ms,
        )?)?;
    } else if tx
        .prepare_cached("UPDATE tasks SET total_size = ?1, updated_at_ms = ?2 WHERE id = ?3;")?
        .execute(params![total, now_ms, task_id.to_string()])?
        == 0
    {
        return confirm_missing_task(&tx, task_id);
    }
    reset_progress(&tx, task_id, total, None, now_ms)?;
    commit_task(tx, cfg, Some(task_id))
}

/// Updates only a task's `destination` (and optionally resets its chunk bitmap), preserving
/// `media_json`, `attempt`, `state`, and (when `!reset_bitmap`) `part_header_crc32`.
pub(crate) fn update_task_destination_tx(
    conn: &mut Connection,
    task_id: TransferId,
    destination: Option<&std::path::Path>,
    reset_bitmap: bool,
    now_ms: i64,
    cfg: &WriterConfig,
) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let size = tx.prepare_cached(
        "UPDATE tasks SET destination = ?1, updated_at_ms = ?2 WHERE id = ?3 RETURNING total_size;",
    )?
        .query_row(params![destination.map(encode_path), now_ms, task_id.to_string()], |row| row.get(0))
        .optional()?;
    match size {
        Some(total) if reset_bitmap => reset_progress(&tx, task_id, total, None, now_ms)?,
        Some(_) => {}
        None => confirm_missing_task(&tx, task_id)?,
    }
    commit_task(tx, cfg, reset_bitmap.then_some(task_id))
}
