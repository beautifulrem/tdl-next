//! Keep the retry record and its in-process reservation together.
use std::path::Path;

use tdl_core::{Namespace, TransferId, TransferKind, TransferTask};

use super::EngineHandle;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};

pub(crate) struct RetryKeyGuard<'a> {
    engine: &'a EngineHandle,
    key: String,
    det_id: TransferId,
}

impl Drop for RetryKeyGuard<'_> {
    fn drop(&mut self) {
        self.engine
            .inner
            .transfers
            .active_retry_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

impl EngineHandle {
    pub(crate) fn acquire_retry_key(
        &self,
        key: String,
        det_id: TransferId,
    ) -> Result<RetryKeyGuard<'_>, EngineError> {
        let mut keys = self
            .inner
            .transfers
            .active_retry_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !keys.insert(key.clone()) {
            return Err(EngineError::transfer_in_progress(det_id));
        }
        Ok(RetryKeyGuard {
            engine: self,
            det_id,
            key,
        })
    }
}

impl RetryKeyGuard<'_> {
    /// Reuse a matching paused retry when the deterministic ID is terminal.
    pub(crate) async fn retry_id(
        &self,
        namespace: &Namespace,
        kind: TransferKind,
        matches_task: impl FnOnce(&TransferTask) -> bool,
    ) -> Result<TransferId, EngineError> {
        let engine = self.engine;
        if let Some(raw) = engine.storage().get_app_metadata(&self.key).await?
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
            .save_app_metadata(&self.key, &fresh.to_string(), tdl_core::now_unix_ms())
            .await?;
        Ok(fresh)
    }

    /// Discard superseded idle state only after checking that no transfer is running.
    pub(crate) async fn prepare_restart(
        &self,
        namespace: &Namespace,
        kind: TransferKind,
        download_dest: Option<&Path>,
    ) -> Result<(), EngineError> {
        let engine = self.engine;
        let det_id = self.det_id;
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
            return Err(EngineError::transfer_in_progress(det_id));
        }
        if let Some(raw) = engine.storage().get_app_metadata(&self.key).await? {
            if let Some(task) = load_idle_tracked_retry(engine, &raw, namespace, kind).await? {
                cancel_superseded_idle_retry(engine, task.id).await?;
            }
            engine
                .storage()
                .delete_app_metadata_if(&self.key, &raw)
                .await?;
        }
        Ok(())
    }

    /// The transfer is already committed. The next attempt ignores a stale terminal record.
    pub(crate) async fn completed(&self, task_id: TransferId) {
        if task_id != self.det_id
            && let Err(err) = self
                .engine
                .storage()
                .delete_app_metadata_if(&self.key, &task_id.to_string())
                .await
        {
            tracing::warn!(%task_id, error = %err, "could not remove completed retry record");
            self.engine.bus().emit(EngineEvent::LogNotice {
                level: NoticeLevel::Warn,
                task_id: Some(task_id),
                message: "Transfer completed, but its retry record could not be removed".into(),
            });
        }
    }
}

async fn cancel_superseded_idle_retry(
    engine: &EngineHandle,
    retry_id: TransferId,
) -> Result<(), EngineError> {
    match engine.cancel_idle_task(retry_id).await {
        Ok(()) | Err(EngineError::NotFound(_)) => Ok(()),
        Err(EngineError::InvalidState(_, state)) if state.is_terminal() => Ok(()),
        Err(EngineError::InvalidState(_, _)) => Err(EngineError::transfer_in_progress(retry_id)),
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
        return Err(EngineError::transfer_in_progress(retry_id));
    }
    let Some(task) = engine.storage().get_task(retry_id).await? else {
        return Ok(None);
    };
    if task.kind != kind || task.namespace != *namespace || task.state.is_terminal() {
        return Ok(None);
    }
    if task.state.is_active() {
        return Err(EngineError::transfer_in_progress(retry_id));
    }
    Ok(Some(task))
}
