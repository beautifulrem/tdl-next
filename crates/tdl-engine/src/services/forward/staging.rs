//! Recovery records for temporary media that can outlive a killed clone process.

use std::path::Path;

use serde::{Deserialize, Serialize};
use tdl_core::{SafePath, TransferId, TransferKind};
use tdl_storage::{decode_path, encode_path};

use crate::scheduler::now_unix_ms;
use crate::services::up::FileIdentity;
use crate::{EngineError, EngineHandle};

const PREFIX: &str = "clone_staging:";

#[derive(Serialize, Deserialize)]
pub(super) struct CloneStage {
    download: TransferId,
    upload: TransferId,
    path: String,
    file: Option<FileIdentity>,
}

impl CloneStage {
    pub(super) async fn new(
        engine: &EngineHandle,
        dir: &Path,
        name: &str,
        download: TransferId,
        upload: TransferId,
    ) -> Result<Self, EngineError> {
        let dir = dir.to_owned();
        let path = tokio::task::spawn_blocking(move || std::fs::canonicalize(dir))
            .await
            .map_err(|e| EngineError::Io(e.to_string()))??
            .join(name);
        let stage = Self {
            download,
            upload,
            path: encode_path(&path),
            file: None,
        };
        stage.save(engine).await?;
        Ok(stage)
    }

    fn key(&self) -> String {
        format!("{PREFIX}{}", self.download)
    }

    async fn save(&self, engine: &EngineHandle) -> Result<(), EngineError> {
        let json = serde_json::to_string(self).map_err(|e| EngineError::Storage(e.to_string()))?;
        engine
            .storage()
            .save_app_metadata(&self.key(), &json, now_unix_ms())
            .await?;
        Ok(())
    }

    pub(super) async fn record_file(
        &mut self,
        engine: &EngineHandle,
        path: &Path,
    ) -> Result<(), EngineError> {
        if encode_path(path) != self.path {
            return Err(EngineError::UnsafePath("clone staging path changed".into()));
        }
        let path = path.to_owned();
        self.file = Some(
            tokio::task::spawn_blocking(move || {
                let (_, meta) = tdl_storage::open_regular_file_nofollow(&path)?;
                Ok::<_, EngineError>(FileIdentity::from_path(&path, &meta))
            })
            .await
            .map_err(|e| EngineError::Io(e.to_string()))??,
        );
        self.save(engine).await
    }

    pub(super) async fn forget(&self, engine: &EngineHandle) -> Result<(), EngineError> {
        engine.storage().delete_app_metadata(&self.key()).await?;
        Ok(())
    }

    async fn recover(&self, engine: &EngineHandle) -> Result<(), EngineError> {
        let path = decode_path(&self.path)?;
        // Read both halves of the recorded clone from the same storage snapshot.
        let tasks = engine
            .storage()
            .get_tasks_by_ids(&[self.download, self.upload])
            .await?;
        for (id, kind) in [
            (self.download, TransferKind::Download),
            (self.upload, TransferKind::Upload),
        ] {
            // Startup reconciliation holds the global exclusive lock and
            // processes recorded clone files for every namespace.
            if let Some(task) = tasks.get(&id) {
                if task.kind != kind || task.destination.as_deref() != Some(&path) {
                    return Err(EngineError::UnsafePath(self.path.clone()));
                }
                if !task.state.is_terminal() {
                    engine.cancel_idle_task(id).await?;
                }
            }
        }
        let root = engine.config().app.data_dir.join("staging");
        let identity = self.file;
        tokio::task::spawn_blocking(move || cleanup_recorded_file(&root, &path, identity))
            .await
            .map_err(|e| EngineError::Io(e.to_string()))??;
        self.forget(engine).await
    }
}

// Only remove the one recorded regular file and an empty directory. Other
// files in the same directory and untracked clone directories are left alone.
fn cleanup_recorded_file(
    root: &Path,
    path: &Path,
    identity: Option<FileIdentity>,
) -> Result<(), EngineError> {
    if !root.try_exists()? {
        return Ok(());
    }
    tdl_storage::reject_symlink_entry(root)?;
    let root = std::fs::canonicalize(root)?;
    let invalid = || EngineError::UnsafePath("clone staging path changed".into());
    let rel = path.strip_prefix(&root).map_err(|_| invalid())?;
    let dir = rel.parent().ok_or_else(invalid)?;
    if dir.components().count() != 1 || !dir.to_str().is_some_and(|s| s.starts_with("clone_")) {
        return Err(invalid());
    }
    let safe = SafePath::resolve_contained(&root, rel)?;
    if safe.as_path() != path {
        return Err(invalid());
    }
    if path.try_exists()? {
        let (_, meta) = tdl_storage::open_regular_file_nofollow(path)?;
        if identity != Some(FileIdentity::from_path(path, &meta)) {
            return Err(invalid());
        }
        safe.remove_existing_file_checked()?;
    }
    match std::fs::remove_dir(root.join(dir)) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// Called under the exclusive transfer lock, after interrupted tasks have been paused.
pub(crate) async fn recover_interrupted_clones(engine: &EngineHandle) -> Result<(), EngineError> {
    for (key, raw) in engine.storage().list_app_metadata_prefix(PREFIX).await? {
        match serde_json::from_str::<CloneStage>(&raw) {
            Ok(stage) if stage.key() == key => {
                if let Err(err) = stage.recover(engine).await {
                    tracing::warn!(%key, %err, "preserving unresolved clone staging record");
                }
            }
            _ => tracing::warn!(%key, "invalid clone staging record"),
        }
    }
    Ok(())
}
