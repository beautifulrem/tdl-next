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
    PreparedUploadItem, UploadKind, collect_upload_files, compute_upload_idem_key,
    group_upload_batches, prepare_upload_item,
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
        let thumb_paths: Vec<PathBuf> = batches
            .iter()
            .flatten()
            .filter_map(|item| item.file.thumb_path.clone())
            .collect();
        tokio::task::spawn_blocking(move || ThumbRefs::from_paths(thumb_paths))
            .await
            .map_err(|e| EngineError::Io(format!("thumb ref-count task panicked: {e}")))?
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

async fn release_skipped_batch_thumbs(
    batch: &[PreparedUploadItem],
    thumbs: &mut ThumbRefs,
    removed_files: &mut Vec<PathBuf>,
) -> Result<(), EngineError> {
    let paths: Vec<PathBuf> = batch
        .iter()
        .filter_map(|item| item.file.thumb_path.clone())
        .collect();
    if paths.is_empty() {
        return Ok(());
    }
    let mut state = std::mem::take(thumbs);
    let (next_state, res) = tokio::task::spawn_blocking(move || {
        let mut removed = Vec::new();
        for thumb in paths {
            if let Err(err) = state.release(&thumb, false, &mut removed) {
                return (state, Err(err));
            }
        }
        (state, Ok(removed))
    })
    .await
    .map_err(|e| EngineError::Io(format!("release upload thumbs task panicked: {e}")))?;
    *thumbs = next_state;
    removed_files.extend(res?);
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
            thumb_path: item.file.thumb_path.clone(),
            target: target_peer.clone(),
            sent_message_ids: sent_ids.to_vec(),
        });
    }
    if !remove {
        return Ok(());
    }
    // Strictly post-confirm removal of source files, and ref-counted removal of .thumb
    // sidecars only after the final batch referencing them confirms delivery.
    let to_remove: Vec<(PathBuf, Option<PathBuf>)> = batch
        .iter()
        .map(|item| (item.file.path.clone(), item.file.thumb_path.clone()))
        .collect();
    let mut state = std::mem::take(thumbs);
    let (next_state, res) = tokio::task::spawn_blocking(move || {
        let mut removed = Vec::new();
        for (src, thumb_opt) in to_remove {
            if let Err(err) = std::fs::remove_file(&src)
                .map_err(|e| EngineError::from_io_with_path(src.display().to_string(), e))
            {
                return (state, Err(err));
            }
            removed.push(src);
            if let Some(thumb) = thumb_opt
                && let Err(err) = state.release(&thumb, true, &mut removed)
            {
                return (state, Err(err));
            }
        }
        (state, Ok(removed))
    })
    .await
    .map_err(|e| EngineError::Io(format!("remove uploaded files task panicked: {e}")))?;
    *thumbs = next_state;
    summary.removed_files.extend(res?);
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

        if let Some(ref thumb_path) = item.file.thumb_path {
            let thumb_name = thumb_path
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
                    source_path: item
                        .file
                        .thumb_canon_path
                        .as_deref()
                        .unwrap_or(thumb_path)
                        .to_path_buf(),
                    upload_name: thumb_name,
                    mime_type: item.file.thumb_mime.unwrap_or("image/jpeg").to_string(),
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
    /// Batches of the run still to release each thumb.
    counts: HashMap<PathBuf, usize>,
    /// Thumbs a batch of this run sent.
    sent_this_run: HashSet<PathBuf>,
}

impl ThumbRefs {
    fn from_paths(paths: Vec<PathBuf>) -> Self {
        let mut thumbs = Self::default();
        for thumb in paths {
            *thumbs.counts.entry(thumb_ref_key(&thumb)).or_insert(0) += 1;
        }
        thumbs
    }

    /// Drops one batch's reference to `thumb` and deletes the file once no other batch of the
    /// run still needs it. A batch skipped because an earlier run sent it (`sent == false`)
    /// deletes it only if a batch of this run sent it, so a thumb nothing re-sent stays.
    fn release(
        &mut self,
        thumb: &Path,
        sent: bool,
        removed_files: &mut Vec<PathBuf>,
    ) -> Result<(), EngineError> {
        let key = thumb_ref_key(thumb);
        let remaining = self.counts.get_mut(&key).map(|rem| {
            *rem = rem.saturating_sub(1);
            *rem
        });
        let unused = if sent {
            self.sent_this_run.insert(key);
            remaining.is_none_or(|rem| rem == 0)
        } else {
            remaining == Some(0) && self.sent_this_run.contains(&key)
        };
        if unused {
            match std::fs::remove_file(thumb) {
                Ok(()) => removed_files.push(thumb.to_path_buf()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(EngineError::from_io_with_path(
                        thumb.display().to_string(),
                        e,
                    ));
                }
            }
        }
        Ok(())
    }
}

fn thumb_ref_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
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
