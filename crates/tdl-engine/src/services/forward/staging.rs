//! Staged media copies and their recovery records.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tdl_core::{MediaDescriptor, SafePath, TransferId, TransferKind, sanitize_filename_component};
use tdl_protocol::{MessageEntityData, MessageSummary, SendMediaRequest};
use tdl_storage::{decode_path, encode_path};

use super::{Delivery, ForwardOptions, ForwardTarget, resolve_cloned_text};
use crate::scheduler::{KernelDownloadRequest, KernelUploadRequest};
use crate::services::dl::{DownloadTarget, ReviewedDestination};
use crate::services::file_identity::FileIdentity;
use crate::services::{MAX_GROUP_SIZE, media_display_name, retry_rpc};
use crate::{CancelToken, EngineError, EngineHandle};

const PREFIX: &str = "clone_staging:";

#[derive(Serialize, Deserialize)]
struct CloneStage {
    download: TransferId,
    upload: TransferId,
    path: String,
    file: Option<FileIdentity>,
}

impl CloneStage {
    fn key(&self) -> String {
        format!("{PREFIX}{}", self.download)
    }

    async fn save(&self, engine: &EngineHandle) -> Result<(), EngineError> {
        let json = serde_json::to_string(self).map_err(|e| EngineError::Storage(e.to_string()))?;
        engine
            .storage()
            .save_app_metadata(&self.key(), &json, tdl_core::now_unix_ms())
            .await?;
        Ok(())
    }

    async fn record_file(&mut self, engine: &EngineHandle, path: &Path) -> Result<(), EngineError> {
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

    async fn forget(&self, engine: &EngineHandle) -> Result<(), EngineError> {
        engine.storage().delete_app_metadata(&self.key()).await?;
        Ok(())
    }

    // Forget a journal only after both task rows and the temporary file
    // are settled. A cleanup error must not replace the transfer error.
    async fn recover_or_warn(&self, engine: &EngineHandle) {
        if let Err(err) = self.recover(engine).await {
            tracing::warn!(key = %self.key(), %err, "preserving unresolved clone staging record");
        }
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
        safe.remove_existing_file_if_same(&meta)?;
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
            Ok(stage) if stage.key() == key => stage.recover_or_warn(engine).await,
            _ => tracing::warn!(%key, "invalid clone staging record"),
        }
    }
    Ok(())
}

async fn stage_and_upload_item(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    msg: &MessageSummary,
    idx: usize,
    run_dir: &std::path::Path,
    (caption, caption_entities): (String, Vec<MessageEntityData>),
    cancel: &CancelToken,
) -> Result<
    (
        tdl_protocol::UploadedFileDescriptor,
        Option<serde_json::Value>,
    ),
    EngineError,
> {
    let media_desc = MediaDescriptor::try_from(msg.clone())?;
    let raw_name = media_display_name(msg);
    let safe_name = sanitize_filename_component(&raw_name, 200)
        .unwrap_or_else(|_| format!("clone_{}_{}.bin", msg.id, idx));
    let mime_type = media_desc
        .mime_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let is_photo = matches!(
        &media_desc.location,
        tdl_protocol::FileLocation::Photo { .. }
    );

    let name = format!("{idx}_{safe_name}");
    let staged_path = run_dir.join(&name);
    let mut stage = CloneStage {
        download: TransferId::new(),
        upload: TransferId::new(),
        path: encode_path(&staged_path),
        file: None,
    };
    stage.save(engine).await?;
    let up_res = async {
        let download = engine
            .run_download_to(
                KernelDownloadRequest {
                    task_id: Some(stage.download),
                    namespace: opts.namespace.clone(),
                    media: media_desc,
                    base_dir: run_dir.to_path_buf(),
                    relative_path: PathBuf::from(name),
                    create_base_dir: false,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: false,
                    takeout: None,
                },
                DownloadTarget::CloneStage,
                opts.expected_plan
                    .as_ref()
                    .map(|_| ReviewedDestination::new(staged_path.clone(), None, None)),
                cancel.child_token(),
            )
            .await;
        if let Err(EngineError::PartialDownload { source, .. }) = download {
            // The renamed file belongs to this clone. Record it for cleanup
            // without returning a soon-to-be-deleted path to the caller.
            if let Err(err) = stage.record_file(engine, &staged_path).await {
                tracing::warn!(%err, "could not record published clone for cleanup");
            }
            return Err(*source);
        }
        let download = download?;
        stage.record_file(engine, &download.destination).await?;
        engine
            .run_upload(
                KernelUploadRequest {
                    task_id: Some(stage.upload),
                    namespace: opts.namespace.clone(),
                    source_path: download.destination,
                    upload_name: raw_name,
                    mime_type,
                    is_photo,
                    caption,
                    restart: false,
                    pause_on_cancel: false,
                },
                cancel.child_token(),
            )
            .await
    }
    .await;
    let mut up_handle = match up_res {
        Ok(handle) => handle,
        Err(err) => {
            stage.recover_or_warn(engine).await;
            return Err(err);
        }
    };
    // Release each file before staging the rest of the album.
    match tokio::task::spawn_blocking(move || std::fs::remove_file(staged_path)).await {
        Ok(Ok(())) => stage.forget(engine).await?,
        Ok(Err(err)) => tracing::warn!(%err, "deferring clone file cleanup"),
        Err(err) => tracing::warn!(%err, "clone file cleanup task failed"),
    }

    up_handle.descriptor.caption_entities = caption_entities;
    if let Some(ref med) = msg.media {
        up_handle.descriptor.video_meta = med.video_meta;
        up_handle.descriptor.audio_meta = med.audio_meta.clone();
    }
    let tasks = opts.expected_plan.as_ref().map(|_| {
        serde_json::json!({
            "message_id": msg.id,
            "download_task_id": stage.download,
            "upload_task_id": stage.upload,
        })
    });
    Ok((up_handle.descriptor, tasks))
}

pub(super) async fn clone_media_via_staging(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    media_msgs: &[&MessageSummary],
    start_index: usize,
    target: ForwardTarget<'_>,
    delivery: &mut Delivery,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    // Protected or re-upload fallback: stage inside `config.app.data_dir/staging` with RAII Drop cleanup.
    let data_dir = engine.config().app.data_dir.clone();
    let staging_root = data_dir.join("staging");
    let staging = tokio::task::spawn_blocking(move || -> Result<tempfile::TempDir, EngineError> {
        tdl_storage::ensure_secure_dir(&data_dir)?;
        tdl_storage::ensure_secure_dir(&staging_root)?;
        // Match the canonical paths recorded by downloads for every item in this batch.
        let staging_root = std::fs::canonicalize(staging_root)?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("clone_");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        builder
            .tempdir_in(&staging_root)
            .map_err(|e| EngineError::from_io_with_path(staging_root.display().to_string(), e))
    })
    .await
    .map_err(|e| EngineError::Io(format!("create clone staging dir task panicked: {e}")))??;

    let res: Result<(), EngineError> = async {
        for (chunk_offset, chunk) in media_msgs.chunks(MAX_GROUP_SIZE).enumerate() {
            let in_album = chunk.len() > 1;
            let mut descriptors = Vec::with_capacity(chunk.len());
            let mut staged = Vec::new();
            for (local_idx, m) in chunk.iter().enumerate() {
                if cancel.is_cancelled() {
                    return Err(EngineError::Canceled);
                }
                let idx = start_index + chunk_offset * MAX_GROUP_SIZE + local_idx;
                let (mut desc, tasks) = stage_and_upload_item(
                    engine,
                    opts,
                    m,
                    idx,
                    staging.path(),
                    resolve_cloned_text(m, target.edited_caption, opts.drop_captions, local_idx),
                    cancel,
                )
                .await?;
                staged.extend(tasks);
                if in_album
                    && !desc.is_photo
                    && desc.video_meta.is_none()
                    && desc.audio_meta.is_none()
                {
                    desc.force_file = true;
                }
                descriptors.push(desc);
            }

            let req = SendMediaRequest {
                target: target.peer.clone(),
                reply_to_topic_id: target.topic_id,
                silent: opts.silent,
                items: descriptors,
            };
            let batch_ids = retry_rpc(engine, Some(target.peer), cancel, || {
                engine.backend().send_media(req.clone())
            })
            .await?;
            delivery.confirm_clone(chunk, batch_ids)?;
            delivery.staged.extend(staged);
        }
        Ok(())
    }
    .await;

    match tokio::task::spawn_blocking(move || staging.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::warn!(%err, "clone directory cleanup failed"),
        Err(err) => tracing::warn!(%err, "clone directory cleanup task failed"),
    }
    res
}
