mod discover;
mod remove;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tdl_core::{Namespace, TransferId};
use tdl_protocol::{MessageEntityData, PeerRefData, SendMediaRequest, encode_hex_lower};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::scheduler::{KernelUploadRequest, now_unix_ms};
use crate::services::{
    deterministic_transfer_id, ext_filters, html, resolve_peer_str, retry_on_flood_and_slowmode,
};
use crate::transfer_lock::{
    ExclusiveTransferLock, TransferLockGuard, transfer_lock_path, try_exclusive_transfer_lock,
};
use discover::{
    FileIdentity, PreparedUploadItem, UploadKind, ValidatedThumb, collect_upload_files,
    compute_upload_idem_key, group_upload_batches, prepare_upload_item,
};
use remove::{recover_pending, remove_source, remove_thumbnail};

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

/// One planned upload as `EngineHandle::preview_upload` reports it, resolved without
/// sending media, writing task state, or removing sources.
#[derive(Debug, Serialize)]
pub struct UploadPreviewItem {
    #[serde(serialize_with = "crate::services::serialize_path_display")]
    pub source_path: PathBuf,
    pub total_bytes: u64,
    pub target_peer_id: i64,
    pub topic_id: Option<i32>,
    pub batch: usize,
    pub kind: &'static str,
    pub thumb_path: Option<String>,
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
    mut preview: Option<&mut Vec<UploadPreviewItem>>,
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
    if preview.is_none() {
        recover_pending(engine).await?;
    }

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
    let mut thumbs = if opts.remove && preview.is_none() {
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

    for (batch_index, batch) in batches.into_iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let idem_key =
            compute_upload_idem_key(&opts.namespace, &target_peer, topic_id, raw_caption, &batch);
        let _idem_lock = if preview.is_none() {
            acquire_upload_idem_lock(engine, &idem_key, &cancel).await?
        } else {
            None
        };
        if !opts.restart
            && let Some(raw) = engine.storage().get_app_metadata(&idem_key).await?
            && let Ok(rec) = serde_json::from_str::<UploadIdemRecord>(&raw)
            && rec.completed
        {
            if opts.remove && preview.is_none() {
                release_skipped_batch_sources(engine, &batch, &rec, &mut summary.removed_files)
                    .await?;
                release_skipped_batch_thumbs(
                    engine,
                    &batch,
                    &mut thumbs,
                    &mut summary.removed_files,
                )
                .await?;
            }
            summary.skipped_idempotent += batch.len();
            continue;
        }

        // Dry-run previews report the planned batch without uploading or sending.
        if let Some(items) = preview.as_mut() {
            items.extend(batch.into_iter().map(|item| UploadPreviewItem {
                source_path: item.file.path,
                total_bytes: item.file.size,
                target_peer_id: target_peer.id,
                topic_id,
                batch: batch_index + 1,
                kind: match item.kind {
                    UploadKind::Photo => "photo",
                    UploadKind::Video(_) => "video",
                    UploadKind::Audio => "audio",
                    UploadKind::Document => "document",
                },
                thumb_path: item.thumb.map(|t| t.path.display().to_string()),
            }));
            continue;
        }

        let sent_ids =
            upload_and_send_batch(engine, &batch_ctx, &idem_key, &batch, &cancel).await?;
        record_confirmed_batch(
            engine,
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

async fn acquire_upload_idem_lock(
    engine: &EngineHandle,
    idem_key: &str,
    cancel: &CancelToken,
) -> Result<Option<TransferLockGuard>, EngineError> {
    let Some(base) = transfer_lock_path(engine.storage(), engine.config()) else {
        return Ok(None);
    };
    let digest = Sha256::digest(idem_key.as_bytes());
    let lock_path = base.with_file_name(format!("tdln.upload.{}.lock", encode_hex_lower(&digest)));
    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        match try_exclusive_transfer_lock(Some(lock_path.clone())).await? {
            ExclusiveTransferLock::Acquired(guard) => return Ok(guard),
            ExclusiveTransferLock::Contended => tokio::select! {
                () = cancel.cancelled() => return Err(EngineError::Canceled),
                () = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
            },
        }
    }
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
    engine: &EngineHandle,
    batch: &[PreparedUploadItem],
    rec: &UploadIdemRecord,
    removed_files: &mut Vec<PathBuf>,
) -> Result<(), EngineError> {
    if rec.source_identities.len() != batch.len() {
        return Ok(());
    }
    for (item, identity) in batch.iter().zip(&rec.source_identities) {
        if remove_source(engine, &item.file, Some(identity)).await? {
            removed_files.push(item.file.path.clone());
        }
    }
    Ok(())
}

async fn release_skipped_batch_thumbs(
    engine: &EngineHandle,
    batch: &[PreparedUploadItem],
    thumbs: &mut ThumbRefs,
    removed_files: &mut Vec<PathBuf>,
) -> Result<(), EngineError> {
    let to_delete: Vec<&ValidatedThumb> = batch
        .iter()
        .filter_map(|item| {
            let thumb = item.thumb.as_ref()?;
            thumbs.release(&thumb.canon_path, false).then_some(thumb)
        })
        .collect();
    remove_thumb_files(engine, to_delete, removed_files).await
}

async fn remove_thumb_files(
    engine: &EngineHandle,
    thumbnails: Vec<&ValidatedThumb>,
    removed_files: &mut Vec<PathBuf>,
) -> Result<(), EngineError> {
    for thumb in thumbnails {
        if remove_thumbnail(engine, thumb).await? {
            removed_files.push(thumb.path.clone());
        }
    }
    Ok(())
}

async fn record_confirmed_batch(
    engine: &EngineHandle,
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
    let mut thumbs_to_remove = Vec::new();
    for item in batch {
        if remove_source(engine, &item.file, None).await? {
            summary.removed_files.push(item.file.path.clone());
        }
        if let Some(thumb) = item.thumb.as_ref()
            && thumbs.release(&thumb.canon_path, true)
        {
            thumbs_to_remove.push(thumb);
        }
    }
    remove_thumb_files(engine, thumbs_to_remove, &mut summary.removed_files).await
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
