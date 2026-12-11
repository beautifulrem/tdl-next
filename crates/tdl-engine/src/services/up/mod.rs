mod discover;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tdl_core::{Namespace, TransferId};
use tdl_protocol::{MessageEntityData, PeerRefData, SendMediaRequest};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::scheduler::{KernelUploadRequest, now_unix_ms};
use crate::services::{
    deterministic_transfer_id, ext_filters, html, resolve_peer_str, retry_on_flood_and_slowmode,
};
use discover::{
    DiscoveredFile, FileIdentity, PreparedUploadItem, UploadKind, collect_upload_files,
    compute_upload_idem_key, group_upload_batches, prepare_upload_item,
};

/// Headless options for `EngineHandle::submit_upload`.
#[derive(Debug, Clone, Default)]
pub struct UploadOptions {
    pub namespace: Namespace,
    pub paths: Vec<PathBuf>,
    pub include_exts: Vec<String>,
    pub exclude_exts: Vec<String>,
    pub chat: Option<String>,
    pub topic_id: Option<i32>,
    pub caption: Option<String>,
    pub photo: bool,
    pub group: bool,
    pub remove: bool,
    pub restart: bool,
}

/// Per-file result recorded after `send_media` confirms delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedItemResult {
    pub source_path: PathBuf,
    pub thumb_path: Option<PathBuf>,
    pub target: PeerRefData,
    pub sent_message_ids: Vec<i32>,
}

/// Summary returned by `EngineHandle::submit_upload`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UploadSummary {
    pub uploaded: Vec<UploadedItemResult>,
    pub skipped_idempotent: usize,
    pub removed_files: Vec<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
struct UploadIdemRecord {
    completed: bool,
    sent_message_ids: Vec<i32>,
    #[serde(default)]
    source_identities: Vec<FileIdentity>,
}

pub(crate) async fn submit_upload(
    engine: &EngineHandle,
    opts: UploadOptions,
    cancel: CancelToken,
) -> Result<UploadSummary, EngineError> {
    if opts.paths.is_empty() {
        return Err(EngineError::InvalidInput(
            "missing upload paths".to_string(),
        ));
    }
    if opts.topic_id.is_some_and(|t| t < 0) {
        return Err(EngineError::InvalidInput(
            "--topic must be positive".to_string(),
        ));
    }
    let topic_id = opts.topic_id.filter(|&t| t > 0);
    if topic_id.is_some() && opts.chat.is_none() {
        return Err(EngineError::InvalidInput(
            "--chat should be set when --topic is set".to_string(),
        ));
    }
    let (include_exts, exclude_exts) = ext_filters(&opts.include_exts, &opts.exclude_exts)?;

    let paths_for_scan = opts.paths;
    let discovered = tokio::task::spawn_blocking(move || {
        collect_upload_files(&paths_for_scan, &include_exts, &exclude_exts)
    })
    .await
    .map_err(|e| EngineError::Io(format!("upload file discovery task panicked: {e}")))??;
    if discovered.is_empty() {
        return Err(EngineError::InvalidInput(
            "no eligible files found to upload".to_string(),
        ));
    }

    let target_peer = resolve_peer_str(engine, opts.chat.as_deref().unwrap_or(""), &cancel).await?;
    let raw_caption = opts.caption.as_deref().unwrap_or("");
    let (caption, caption_entities) = if !raw_caption.trim().is_empty() {
        html::parse_telegram_html(raw_caption)?
    } else {
        (String::new(), Vec::new())
    };

    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let photo = opts.photo;
    let prepared = tokio::task::spawn_blocking(move || {
        discovered
            .into_iter()
            .map(|file| prepare_upload_item(file, photo))
            .collect::<Result<Vec<_>, _>>()
    })
    .await
    .map_err(|e| EngineError::Io(format!("upload item preparation task panicked: {e}")))??;

    let batches = group_upload_batches(prepared, opts.group);
    let mut thumbs = if opts.remove {
        ThumbRefs::from_batches(&batches)
    } else {
        ThumbRefs::default()
    };
    let mut summary = UploadSummary::default();

    let batch_ctx = UploadBatchCtx {
        namespace: &opts.namespace,
        target_peer: &target_peer,
        topic_id,
        caption: &caption,
        caption_entities: &caption_entities,
        restart: opts.restart,
    };

    for batch in batches {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let idem_key =
            compute_upload_idem_key(&opts.namespace, &target_peer, topic_id, raw_caption, &batch);
        if !opts.restart
            && let Some(raw) = engine.storage().get_app_metadata(&idem_key).await?
            && let Ok(rec) = serde_json::from_str::<UploadIdemRecord>(&raw)
            && rec.completed
        {
            if opts.remove {
                release_skipped_batch_sources(&batch, &rec, &mut summary.removed_files).await?;
                release_skipped_batch_thumbs(&batch, &mut thumbs, &mut summary.removed_files)
                    .await?;
            }
            summary.skipped_idempotent += batch.len();
            continue;
        }

        let sent_ids =
            upload_and_send_batch(engine, &batch_ctx, &idem_key, &batch, &cancel).await?;
        record_confirmed_batch(
            &batch,
            &target_peer,
            &sent_ids,
            opts.remove,
            &mut thumbs,
            &mut summary,
        )
        .await?;
    }

    Ok(summary)
}

struct UploadBatchCtx<'a> {
    namespace: &'a Namespace,
    target_peer: &'a PeerRefData,
    topic_id: Option<i32>,
    caption: &'a str,
    caption_entities: &'a [MessageEntityData],
    restart: bool,
}

async fn release_skipped_batch_sources(
    batch: &[PreparedUploadItem],
    rec: &UploadIdemRecord,
    removed_files: &mut Vec<PathBuf>,
) -> Result<(), EngineError> {
    if rec.source_identities.len() != batch.len() {
        return Ok(());
    }
    let to_remove: Vec<(DiscoveredFile, FileIdentity)> = batch
        .iter()
        .zip(&rec.source_identities)
        .map(|(item, identity)| (item.file.clone(), *identity))
        .collect();
    let removed = tokio::task::spawn_blocking(move || {
        let mut removed = Vec::new();
        for (file, expected) in to_remove {
            remove_uploaded_source(&file, Some(&expected), &mut removed)?;
        }
        Ok::<Vec<PathBuf>, EngineError>(removed)
    })
    .await
    .map_err(|e| EngineError::Io(format!("release uploaded sources task panicked: {e}")))??;
    removed_files.extend(removed);
    Ok(())
}

async fn release_skipped_batch_thumbs(
    batch: &[PreparedUploadItem],
    thumbs: &mut ThumbRefs,
    removed_files: &mut Vec<PathBuf>,
) -> Result<(), EngineError> {
    let to_delete: Vec<PathBuf> = batch
        .iter()
        .filter_map(|item| {
            let thumb = item.thumb.as_ref()?;
            thumbs
                .release(&thumb.canon_path, false)
                .then(|| thumb.path.clone())
        })
        .collect();
    if to_delete.is_empty() {
        return Ok(());
    }
    let removed = tokio::task::spawn_blocking(move || {
        let mut removed = Vec::new();
        for thumb in to_delete {
            remove_thumb_if_exists(&thumb, &mut removed)?;
        }
        Ok::<Vec<PathBuf>, EngineError>(removed)
    })
    .await
    .map_err(|e| EngineError::Io(format!("release upload thumbs task panicked: {e}")))??;
    removed_files.extend(removed);
    Ok(())
}

async fn record_confirmed_batch(
    batch: &[PreparedUploadItem],
    target_peer: &PeerRefData,
    sent_ids: &[i32],
    remove: bool,
    thumbs: &mut ThumbRefs,
    summary: &mut UploadSummary,
) -> Result<(), EngineError> {
    for item in batch {
        summary.uploaded.push(UploadedItemResult {
            source_path: item.file.path.clone(),
            thumb_path: item.thumb.as_ref().map(|t| t.path.clone()),
            target: target_peer.clone(),
            sent_message_ids: sent_ids.to_vec(),
        });
    }
    if !remove {
        return Ok(());
    }
    // Strictly post-confirm removal of source files, and ref-counted removal of .thumb
    // sidecars only after the final batch referencing them confirms delivery.
    let to_remove: Vec<(DiscoveredFile, Option<PathBuf>)> = batch
        .iter()
        .map(|item| {
            let thumb_to_delete = item.thumb.as_ref().and_then(|thumb| {
                thumbs
                    .release(&thumb.canon_path, true)
                    .then(|| thumb.path.clone())
            });
            (item.file.clone(), thumb_to_delete)
        })
        .collect();
    let removed = tokio::task::spawn_blocking(move || {
        let mut removed = Vec::new();
        for (file, thumb_opt) in to_remove {
            remove_uploaded_source(&file, None, &mut removed)?;
            if let Some(thumb) = thumb_opt {
                remove_thumb_if_exists(&thumb, &mut removed)?;
            }
        }
        Ok::<Vec<PathBuf>, EngineError>(removed)
    })
    .await
    .map_err(|e| EngineError::Io(format!("remove uploaded files task panicked: {e}")))??;
    summary.removed_files.extend(removed);
    Ok(())
}

async fn upload_single_file(
    engine: &EngineHandle,
    seed: &str,
    restart_flag: bool,
    mut req: KernelUploadRequest,
    cancel: &CancelToken,
) -> Result<tdl_protocol::UploadedFileDescriptor, EngineError> {
    let det_id = deterministic_transfer_id(seed.as_bytes());
    let (task_id, restart, _retry_guard) =
        resolve_upload_task_id(engine, &req.namespace, det_id, restart_flag).await?;
    req.task_id = Some(task_id);
    req.restart = restart;
    let res = engine.run_upload(req, cancel.child_token()).await?;
    if task_id != det_id {
        let _ = engine
            .storage()
            .delete_app_metadata(&upload_retry_key(det_id))
            .await;
    }
    Ok(res.descriptor)
}

async fn upload_and_send_batch(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    idem_key: &str,
    batch: &[PreparedUploadItem],
    cancel: &CancelToken,
) -> Result<Vec<i32>, EngineError> {
    let in_album = batch.len() > 1;
    let mut descriptors = Vec::with_capacity(batch.len());

    for (idx, item) in batch.iter().enumerate() {
        let mut descriptor = upload_single_file(
            engine,
            &format!("{idem_key}|main|{idx}"),
            ctx.restart,
            KernelUploadRequest {
                task_id: None,
                namespace: ctx.namespace.clone(),
                source_path: item.file.canon_path.clone(),
                upload_name: item.upload_name.clone(),
                mime_type: item.mime_type.clone(),
                is_photo: item.kind.is_photo(),
                caption: if idx == 0 {
                    ctx.caption.to_string()
                } else {
                    String::new()
                },
                restart: false,
                pause_on_cancel: true,
            },
            cancel,
        )
        .await?;

        if let Some(ref thumb) = item.thumb {
            let thumb_name = thumb
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("thumb.jpg")
                .to_string();
            let thumb_desc = upload_single_file(
                engine,
                &format!("{idem_key}|thumb|{idx}"),
                ctx.restart,
                KernelUploadRequest {
                    task_id: None,
                    namespace: ctx.namespace.clone(),
                    source_path: thumb.canon_path.clone(),
                    upload_name: thumb_name,
                    mime_type: thumb.mime.to_string(),
                    is_photo: false,
                    caption: String::new(),
                    restart: false,
                    pause_on_cancel: true,
                },
                cancel,
            )
            .await?;
            descriptor.thumb = Some(Box::new(thumb_desc));
        }

        if idx == 0 {
            descriptor.caption_entities = ctx.caption_entities.to_vec();
        }
        match item.kind {
            UploadKind::Photo => {}
            UploadKind::Video(vm) => {
                descriptor.video_meta = Some(vm);
            }
            UploadKind::Audio => {
                descriptor.audio_meta = item.audio_meta.clone();
            }
            UploadKind::Document => {
                descriptor.force_file = in_album;
            }
        }
        descriptors.push(descriptor);
    }

    let send_req = SendMediaRequest {
        target: ctx.target_peer.clone(),
        reply_to_topic_id: ctx.topic_id,
        silent: false,
        items: descriptors,
    };
    let sent_ids = retry_on_flood_and_slowmode(engine, ctx.target_peer.id, cancel, || {
        engine.backend().send_media(send_req.clone())
    })
    .await?;

    // Persist idempotency completion ONLY after send_media succeeds.
    let rec_json = serde_json::to_string(&UploadIdemRecord {
        completed: true,
        sent_message_ids: sent_ids.clone(),
        source_identities: batch.iter().map(|item| item.file.identity).collect(),
    })
    .map_err(|e| EngineError::Io(e.to_string()))?;
    engine
        .storage()
        .save_app_metadata(idem_key, &rec_json, now_unix_ms())
        .await?;

    Ok(sent_ids)
}

/// `--rm` bookkeeping for `.thumb` sidecars that several batches of one run may share.
#[derive(Default)]
struct ThumbRefs {
    /// Batches of the run still to release each canonical thumb path.
    counts: HashMap<PathBuf, usize>,
    /// Canonical thumb paths a batch of this run sent.
    sent_this_run: HashSet<PathBuf>,
}

impl ThumbRefs {
    fn from_batches(batches: &[Vec<PreparedUploadItem>]) -> Self {
        let mut thumbs = Self::default();
        for canon in batches
            .iter()
            .flatten()
            .filter_map(|item| item.thumb.as_ref().map(|t| &t.canon_path))
        {
            *thumbs.counts.entry(canon.clone()).or_insert(0) += 1;
        }
        thumbs
    }

    /// Drops one batch's reference to `canon` and reports whether the thumb file should be
    /// deleted now. A batch skipped because an earlier run sent it (`sent == false`) deletes
    /// it only if a batch of this run sent it, so a thumb nothing re-sent stays.
    fn release(&mut self, canon: &Path, sent: bool) -> bool {
        let remaining = self.counts.get_mut(canon).map(|rem| {
            *rem = rem.saturating_sub(1);
            *rem
        });
        if sent {
            self.sent_this_run.insert(canon.to_path_buf());
            remaining.is_none_or(|rem| rem == 0)
        } else {
            remaining == Some(0) && self.sent_this_run.contains(canon)
        }
    }
}

fn remove_uploaded_source(
    file: &DiscoveredFile,
    expected: Option<&FileIdentity>,
    removed_files: &mut Vec<PathBuf>,
) -> Result<(), EngineError> {
    let src = &file.path;
    let quarantined = match quarantine_upload_source(src) {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(EngineError::from_io_with_path(
                src.display().to_string(),
                err,
            ));
        }
    };
    let meta = std::fs::symlink_metadata(&quarantined)
        .map_err(|e| EngineError::from_io_with_path(quarantined.display().to_string(), e))?;
    let expected = expected.unwrap_or(&file.identity);
    if meta.file_type().is_symlink() || !meta.is_file() || !expected.matches(&meta) {
        let restore = crate::disk::move_file_checked(&quarantined, src, false, || {
            format!(
                "refusing to overwrite '{}' while restoring replaced upload source",
                src.display()
            )
        });
        let detail = match restore {
            Ok(()) => "replacement restored".to_string(),
            Err(_) => format!("replacement preserved at '{}'", quarantined.display()),
        };
        return Err(EngineError::UnsafePath(format!(
            "upload source '{}' changed after upload; {detail}",
            src.display()
        )));
    }
    std::fs::remove_file(&quarantined)
        .map_err(|e| EngineError::from_io_with_path(quarantined.display().to_string(), e))?;
    removed_files.push(src.clone());
    Ok(())
}

fn quarantine_upload_source(src: &Path) -> std::io::Result<PathBuf> {
    let parent = src
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let quarantined = parent.join(format!(
        ".tdln-rm-{}.tmp",
        TransferId::new().as_uuid().simple()
    ));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use rustix::fs::{RenameFlags, renameat_with};
        let cwd = std::fs::File::open(".")?;
        renameat_with(&cwd, src, &cwd, &quarantined, RenameFlags::NOREPLACE)?;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        std::fs::rename(src, &quarantined)?;
    }
    Ok(quarantined)
}

fn remove_thumb_if_exists(
    thumb: &Path,
    removed_files: &mut Vec<PathBuf>,
) -> Result<(), EngineError> {
    match std::fs::remove_file(thumb) {
        Ok(()) => {
            removed_files.push(thumb.to_path_buf());
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(EngineError::from_io_with_path(
            thumb.display().to_string(),
            e,
        )),
    }
}

fn upload_retry_key(det_id: TransferId) -> String {
    format!("upload_retry:{det_id}")
}

async fn resolve_upload_task_id(
    engine: &EngineHandle,
    namespace: &Namespace,
    det_id: TransferId,
    restart: bool,
) -> Result<(TransferId, bool, crate::engine::RetryKeyGuard), EngineError> {
    let meta_key = upload_retry_key(det_id);
    // Acquire the RetryKeyGuard BEFORE reading `det_id` state to close the check-then-lock gap.
    let guard = engine.acquire_retry_key(meta_key.clone(), det_id)?;
    if restart {
        super::prepare_restart_for_det_id(
            engine,
            &meta_key,
            det_id,
            namespace,
            tdl_core::TransferKind::Upload,
            None,
            &guard,
        )
        .await?;
        return Ok((det_id, true, guard));
    }
    if let Some(existing) = engine.storage().get_task(det_id).await?
        && existing.state.is_terminal()
    {
        let retry_id = super::resolve_tracked_retry_id(
            engine,
            &meta_key,
            namespace,
            tdl_core::TransferKind::Upload,
            |_| true,
            &guard,
        )
        .await?;
        return Ok((retry_id, false, guard));
    }
    Ok((det_id, false, guard))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discover(path: &Path) -> DiscoveredFile {
        collect_upload_files(&[path.to_path_buf()], &[], &[])
            .expect("discover")
            .pop()
            .expect("file")
    }

    #[test]
    fn remove_uploaded_source_deletes_the_confirmed_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("source.bin");
        std::fs::write(&path, b"original").expect("write");
        let file = discover(&path);
        let mut removed = Vec::new();
        remove_uploaded_source(&file, None, &mut removed).expect("remove");
        assert!(!path.exists());
        assert_eq!(removed, vec![path]);
    }

    #[test]
    fn remove_uploaded_source_preserves_a_replacement() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("source.bin");
        std::fs::write(&path, b"original").expect("write original");
        let file = discover(&path);
        std::fs::write(&path, b"replacement").expect("write replacement");
        let mut removed = Vec::new();
        let err = remove_uploaded_source(&file, None, &mut removed)
            .expect_err("replacement must not be deleted");
        assert!(matches!(err, EngineError::UnsafePath(_)));
        assert_eq!(
            std::fs::read(&path).expect("read replacement"),
            b"replacement"
        );
        assert!(removed.is_empty());
        assert!(
            std::fs::read_dir(dir.path())
                .expect("read dir")
                .all(|entry| !entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".tdln-rm-"))
        );
    }
}
