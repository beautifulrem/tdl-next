use std::path::Path;

use tdl_core::{Namespace, TransferId, TransferKind, TransferTask};

use crate::engine::{EngineHandle, RetryKeyGuard};
use crate::error::EngineError;
use crate::scheduler::now_unix_ms;

async fn cancel_superseded_idle_retry(
    engine: &EngineHandle,
    retry_id: TransferId,
) -> Result<(), EngineError> {
    match engine.cancel_idle_task(retry_id).await {
        Ok(()) | Err(EngineError::NotFound(_)) => Ok(()),
        Err(EngineError::InvalidState(_, state)) if state.is_terminal() => Ok(()),
        Err(EngineError::InvalidState(_, _)) => Err(EngineError::InvalidInput(format!(
            "task {retry_id} already has an active transfer in progress"
        ))),
        Err(err) => Err(err),
    }
}

/// Validates a tracked retry metadata value: rejects any active retry task and returns
/// `Ok(Some(task))` when an idle non-terminal retry task exists for `(namespace, kind)`.
async fn load_idle_tracked_retry(
    engine: &EngineHandle,
    raw: &str,
    namespace: &Namespace,
    kind: TransferKind,
) -> Result<Option<TransferTask>, EngineError> {
    let Ok(retry_id) = raw.parse::<TransferId>() else {
        return Ok(None);
    };
    if engine.is_task_active_in_process(retry_id) {
        return Err(EngineError::InvalidInput(format!(
            "task {retry_id} already has an active transfer in progress"
        )));
    }
    let Some(task) = engine.storage().get_task(retry_id).await? else {
        return Ok(None);
    };
    if task.kind != kind || task.namespace != *namespace || task.state.is_terminal() {
        return Ok(None);
    }
    if task.state.is_active() {
        return Err(EngineError::InvalidInput(format!(
            "task {retry_id} already has an active transfer in progress"
        )));
    }
    Ok(Some(task))
}

/// Resolves or allocates the persistent retry [`TransferId`] tracked under `meta_key` when
/// a deterministic task ID is already terminal.
///
/// Caller must hold the [`RetryKeyGuard`] for `meta_key`. Reuses an existing idle
/// non-terminal retry task only if `matches_task` accepts it (canceling superseded idle
/// retries atomically), rejects active retries to prevent concurrent races, and persists a
/// fresh `TransferId` otherwise.
pub(super) async fn resolve_tracked_retry_id(
    engine: &EngineHandle,
    meta_key: &str,
    namespace: &Namespace,
    kind: TransferKind,
    matches_task: impl Fn(&TransferTask) -> bool,
    _guard: &RetryKeyGuard,
) -> Result<TransferId, EngineError> {
    if let Some(raw) = engine.storage().get_app_metadata(meta_key).await?
        && let Some(task) = load_idle_tracked_retry(engine, &raw, namespace, kind).await?
    {
        if matches_task(&task) {
            return Ok(task.id);
        }
        cancel_superseded_idle_retry(engine, task.id).await?;
    }

    let fresh = TransferId::new();
    engine
        .storage()
        .save_app_metadata(meta_key, &fresh.to_string(), now_unix_ms())
        .await?;
    Ok(fresh)
}

/// Validates that neither `det_id` nor its tracked retry task is currently active, atomically
/// cancels any superseded idle retry task so its staging/resume state is discarded cleanly,
/// and deletes `meta_key`. Caller must hold the [`RetryKeyGuard`] for `meta_key`.
pub(super) async fn prepare_restart_for_det_id(
    engine: &EngineHandle,
    meta_key: &str,
    det_id: TransferId,
    namespace: &Namespace,
    kind: TransferKind,
    download_dest: Option<&Path>,
    _guard: &RetryKeyGuard,
) -> Result<(), EngineError> {
    if let Some(dest) = download_dest
        && engine.is_download_path_active(dest)
    {
        return Err(EngineError::InvalidInput(format!(
            "destination '{}' already has an active download in progress",
            dest.display()
        )));
    }
    if engine.is_task_active_in_process(det_id)
        || engine
            .storage()
            .get_task(det_id)
            .await?
            .is_some_and(|t| t.state.is_active())
    {
        return Err(EngineError::InvalidInput(format!(
            "task {det_id} already has an active transfer in progress"
        )));
    }
    if let Some(raw) = engine.storage().get_app_metadata(meta_key).await? {
        if let Some(task) = load_idle_tracked_retry(engine, &raw, namespace, kind).await? {
            cancel_superseded_idle_retry(engine, task.id).await?;
        }
        engine.storage().delete_app_metadata(meta_key).await?;
    }
    Ok(())
}
