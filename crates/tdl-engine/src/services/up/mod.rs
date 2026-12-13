mod discover;
mod remove;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tdl_core::{Namespace, TransferId};
use tdl_protocol::{
    MessageEntityData, PeerRefData, ProtocolError, SendMediaRequest, encode_hex_lower,
};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::scheduler::{KernelUploadRequest, UploadChecks, now_unix_ms, select_upload_part_size};
use crate::services::{
    deterministic_transfer_id, ext_filters, html, resolve_peer_str, retry_on_flood_and_slowmode,
};
use crate::transfer_lock::{ItemLock, acquire_item_lock, transfer_lock_path};
pub(super) use discover::FileIdentity;
use discover::{
    PreparedUploadItem, UploadKind, collect_upload_files, compute_upload_idem_key,
    group_upload_batches, prepare_upload_item,
};
use remove::{Removal, pending_sources, remove_batch};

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
    /// Files the requested batches would remove on success (preview only).
    pub would_remove_files: Vec<PathBuf>,
}

/// One planned upload as `EngineHandle::preview_upload` reports it, resolved without
/// sending media, writing task state, or removing sources.
#[derive(Debug, Serialize)]
pub struct UploadPreviewItem {
    #[serde(serialize_with = "crate::services::serialize_path_display")]
    pub source_path: PathBuf,
    pub total_bytes: u64,
    pub target_peer_id: i64,
    pub target_peer_kind: &'static str,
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
    #[serde(default)]
    thumb_digests: Vec<Option<[u8; 32]>>,
}

impl UploadIdemRecord {
    fn matching(
        receipts: [Option<String>; 2],
        batch: &[PreparedUploadItem],
    ) -> Result<Option<Self>, EngineError> {
        // A new attempt (including --restart) supersedes the old General
        // receipt for these bytes, even while the new send is pending.
        for raw in receipts.into_iter().flatten() {
            let record = Self::decode(&raw, batch)?;
            if record.matches_content(batch) {
                return Ok(Some(record));
            }
        }
        Ok(None)
    }

    fn decode(raw: &str, batch: &[PreparedUploadItem]) -> Result<Self, EngineError> {
        let invalid = || {
            EngineError::Storage(
                "invalid saved upload receipt. Check the destination before using --restart".into(),
            )
        };
        let receipt: Self = serde_json::from_str(raw).map_err(|_| invalid())?;
        let sources = &receipt.source_identities;
        if !sources.is_empty() && sources.len() != batch.len() {
            return Err(invalid());
        }
        // Older receipts predate both sets of digests. A partial set cannot
        // tell us whether the content actually changed.
        if receipt.thumb_digests.is_empty() && sources.iter().all(|id| id.sha256.is_none()) {
            return Ok(receipt);
        }
        let thumbnails_match = receipt
            .thumb_digests
            .iter()
            .map(Option::is_some)
            .eq(batch.iter().map(|item| item.thumb.is_some()));
        if sources.is_empty() || sources.iter().any(|id| id.sha256.is_none()) || !thumbnails_match {
            return Err(invalid());
        }
        Ok(receipt)
    }

    /// Whether this confirmed receipt describes `batch`'s current bytes. Old confirmations
    /// suppress duplicate sends, but cannot authorize deleting unverified files.
    fn matches_content(&self, batch: &[PreparedUploadItem]) -> bool {
        if self.source_identities.iter().all(|id| id.sha256.is_none()) {
            return true;
        }
        self.source_identities.len() == batch.len()
            && self
                .source_identities
                .iter()
                .zip(batch)
                .all(|(id, i)| id.sha256.is_some() && id.sha256 == i.file.identity.sha256)
            && self.thumb_digests.iter().copied().eq(batch
                .iter()
                .map(|i| i.thumb.as_ref().and_then(|t| t.identity.sha256)))
    }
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
    let pending = pending_sources(engine, preview.is_none(), &cancel).await?;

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

    for (batch_index, batch) in batches.into_iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        // General is an ordinary group post. Use the same batch lock,
        // transfer IDs and receipt regardless of how it was selected.
        let key_for = |topic| {
            compute_upload_idem_key(&opts.namespace, &target_peer, topic, raw_caption, &batch)
        };
        let effective_topic = topic_id.filter(|&id| id > 1);
        let idem_key = key_for(effective_topic);
        let _idem_lock = if preview.is_none() {
            acquire_upload_idem_lock(engine, &idem_key, &cancel).await?
        } else {
            None
        };
        let mut receipts = [None, None];
        if !opts.restart {
            receipts[0] = engine.storage().get_app_metadata(&idem_key).await?;
            if effective_topic.is_none() {
                // Older versions stored explicit --topic 1 under its own key.
                receipts[1] = engine.storage().get_app_metadata(&key_for(Some(1))).await?;
            }
        }
        // Hash sources once per batch so idempotent skips, post-send removals, and wire
        // payloads all bind the inspected bytes, not just metadata. Real runs also record
        // per-part digests in the same pass; fresh previews stay hash-free.
        let configured = engine.config().app.part_size;
        let verifying = preview.is_none();
        let has_pending = !opts.restart
            && !pending.is_empty()
            && batch
                .iter()
                .any(|item| pending.contains_key(&item.file.canon_path));
        let mut batch = if preview.is_none() || receipts.iter().any(Option::is_some) || has_pending
        {
            let cancel = cancel.clone();
            tokio::task::spawn_blocking(move || {
                let mut batch = batch;
                let part_size =
                    |size: u64| verifying.then(|| select_upload_part_size(configured, size));
                for item in &mut batch {
                    item.file.checks = item.file.identity.fingerprint(
                        &item.file.canon_path,
                        Some(&cancel),
                        part_size(item.file.size),
                    )?;
                    if let Some(t) = &mut item.thumb {
                        t.checks = t.identity.fingerprint(
                            &t.canon_path,
                            Some(&cancel),
                            part_size(t.identity.size),
                        )?;
                    }
                }
                Ok::<_, EngineError>(batch)
            })
            .await
            .map_err(|e| EngineError::Io(format!("upload fingerprint task failed: {e}")))??
        } else {
            batch
        };
        if has_pending
            && batch.iter().any(|item| {
                pending
                    .get(&item.file.canon_path)
                    .is_some_and(|ids| ids.contains(&item.file.identity))
            })
        {
            return Err(EngineError::InvalidInput(
                "a previous upload was delivered but source cleanup is pending. Resolve the cleanup error or use --restart to resend".into()
            ));
        }
        if let Some(rec) = UploadIdemRecord::matching(receipts, &batch)? {
            if !rec.completed || super::verify_delivery(&rec.sent_message_ids, batch.len()).is_err()
            {
                return Err(EngineError::InvalidResponse(
                    "previous upload has incomplete delivery confirmation; check the destination before using --restart".into(),
                ));
            }
            if opts.remove {
                if preview.is_some() {
                    preview_removals(
                        &batch,
                        Some(&rec),
                        &mut thumbs,
                        &mut summary.would_remove_files,
                    );
                } else {
                    remove_batch(
                        engine,
                        batch_removals(&batch, Some(&rec), &mut thumbs, false),
                        &mut summary.removed_files,
                        &cancel,
                    )
                    .await?;
                }
            }
            summary.skipped_idempotent += batch.len();
            continue;
        }

        // Dry-run previews report the planned batch without uploading or sending.
        if let Some(items) = preview.as_mut() {
            if opts.remove {
                preview_removals(&batch, None, &mut thumbs, &mut summary.would_remove_files);
            }
            items.extend(batch.into_iter().map(|item| UploadPreviewItem {
                source_path: item.file.path,
                total_bytes: item.file.size,
                target_peer_id: target_peer.id,
                target_peer_kind: target_peer.kind.as_str(),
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
            upload_and_send_batch(engine, &batch_ctx, &idem_key, &mut batch, &cancel).await?;
        summary
            .uploaded
            .extend(batch.iter().map(|item| UploadedItemResult {
                source_path: item.file.path.clone(),
                thumb_path: item.thumb.as_ref().map(|t| t.path.clone()),
                target: target_peer.clone(),
                sent_message_ids: sent_ids.clone(),
            }));
        if opts.remove {
            remove_batch(
                engine,
                batch_removals(&batch, None, &mut thumbs, false),
                &mut summary.removed_files,
                &cancel,
            )
            .await?;
        }
    }

    Ok(summary)
}

async fn acquire_upload_idem_lock(
    engine: &EngineHandle,
    idem_key: &str,
    cancel: &CancelToken,
) -> Result<Option<ItemLock>, EngineError> {
    let Some(base) = transfer_lock_path(engine.storage(), engine.config()) else {
        return Ok(None);
    };
    let digest = Sha256::digest(idem_key.as_bytes());
    let lock_path = base.with_file_name(format!("tdln.upload.{}.lock", encode_hex_lower(&digest)));
    acquire_item_lock(&lock_path, cancel).await.map(Some)
}

struct UploadBatchCtx<'a> {
    namespace: &'a Namespace,
    target_peer: &'a PeerRefData,
    topic_id: Option<i32>,
    caption: &'a str,
    caption_entities: &'a [MessageEntityData],
    restart: bool,
}

/// Apply the same eligibility and shared-thumbnail rules to preview and execution.
fn batch_removals<'a>(
    batch: &'a [PreparedUploadItem],
    prior: Option<&UploadIdemRecord>,
    thumbs: &mut ThumbRefs,
    preview: bool,
) -> Vec<Removal<'a>> {
    let mut files = Vec::new();
    for (i, item) in batch.iter().enumerate() {
        if prior.is_none_or(|rec| {
            rec.source_identities.len() == batch.len()
                && rec.source_identities[i].sha256.is_some()
                && rec.source_identities[i] == item.file.identity
        }) {
            files.push(Removal {
                source: &item.file.canon_path,
                display_path: &item.file.path,
                identity: item.file.identity,
            });
        }
    }
    for thumb in batch.iter().filter_map(|item| item.thumb.as_ref()) {
        // Fresh previews have no digest, so model all references by discovery identity.
        let mut identity = thumb.identity;
        if preview {
            identity.sha256 = None;
        }
        if thumbs.release(&thumb.canon_path, identity, prior.is_none()) {
            files.push(Removal {
                source: &thumb.canon_path,
                display_path: &thumb.path,
                identity,
            });
        }
    }
    files
}

fn preview_removals(
    batch: &[PreparedUploadItem],
    prior: Option<&UploadIdemRecord>,
    thumbs: &mut ThumbRefs,
    files: &mut Vec<PathBuf>,
) {
    files.extend(
        batch_removals(batch, prior, thumbs, true)
            .into_iter()
            .map(|item| item.display_path.to_owned()),
    );
}

async fn upload_single_file(
    engine: &EngineHandle,
    seed: &str,
    checks: Option<UploadChecks>,
    restart_flag: bool,
    mut req: KernelUploadRequest,
    cancel: &CancelToken,
) -> Result<tdl_protocol::UploadedFileDescriptor, EngineError> {
    let checks = checks.ok_or_else(|| EngineError::Integrity("missing upload checks".into()))?;
    // The chunk size participates in the deterministic id so a different part layout never
    // collides with stale resume state, while an unchanged file keeps reusing it.
    let det_id = deterministic_transfer_id(format!("{seed}|{}", checks.part_size).as_bytes());
    let (task_id, restart, _retry_guard) =
        resolve_upload_task_id(engine, &req.namespace, det_id, restart_flag).await?;
    req.task_id = Some(task_id);
    req.restart = restart;
    let res = engine
        .run_checked_upload(req, Some(checks), cancel.child_token())
        .await?;
    if task_id != det_id {
        let _ = engine
            .storage()
            .delete_app_metadata_if(&upload_retry_key(det_id), &task_id.to_string())
            .await;
    }
    Ok(res.descriptor)
}

async fn upload_and_send_batch(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    idem_key: &str,
    batch: &mut [PreparedUploadItem],
    cancel: &CancelToken,
) -> Result<Vec<i32>, EngineError> {
    let in_album = batch.len() > 1;
    let mut descriptors = Vec::with_capacity(batch.len());

    for (idx, item) in batch.iter_mut().enumerate() {
        // Bind the upload-task seed to the actual digest so stale interrupted tasks cannot
        // be resumed for same-sized changed bytes.
        let main_digest = item
            .file
            .identity
            .sha256
            .ok_or_else(|| EngineError::Integrity("missing upload fingerprint".into()))?;
        let mut descriptor = upload_single_file(
            engine,
            &format!("{idem_key}|main|{idx}|{}", encode_hex_lower(&main_digest)),
            item.file.checks.take(),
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

        if let Some(ref mut thumb) = item.thumb {
            let thumb_name = thumb
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("thumb.jpg")
                .to_string();
            let thumb_digest = thumb
                .identity
                .sha256
                .ok_or_else(|| EngineError::Integrity("missing upload fingerprint".into()))?;
            let thumb_desc = upload_single_file(
                engine,
                &format!("{idem_key}|thumb|{idx}|{}", encode_hex_lower(&thumb_digest)),
                thumb.checks.take(),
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
    // Preparing the hosted media cannot deliver an album. A failure or
    // interruption here is safe to retry without a pending delivery record.
    let album = if in_album {
        retry_on_flood_and_slowmode(engine, ctx.target_peer, cancel, || {
            engine.backend().prepare_media_album(&send_req)
        })
        .await?
    } else {
        None
    };
    // Make an interrupted send visible even if the process never gets to
    // persist Telegram's reply. The batch lock covers both receipt writes.
    let mut record = UploadIdemRecord {
        completed: false,
        sent_message_ids: Vec::new(),
        source_identities: batch.iter().map(|item| item.file.identity).collect(),
        thumb_digests: batch
            .iter()
            .map(|i| i.thumb.as_ref().and_then(|t| t.identity.sha256))
            .collect(),
    };
    let previous = engine.storage().get_app_metadata(idem_key).await?;
    let pending = serde_json::to_string(&record).map_err(|e| EngineError::Io(e.to_string()))?;
    engine
        .storage()
        .save_app_metadata(idem_key, &pending, now_unix_ms())
        .await?;

    let uncertain = AtomicBool::new(false);
    let send = retry_on_flood_and_slowmode(engine, ctx.target_peer, cancel, || async {
        uncertain.store(true, Ordering::Relaxed);
        let result = match &album {
            Some(req) => engine.backend().send_existing_media(req.clone()).await,
            None => engine.backend().send_media(send_req.clone()).await,
        };
        if matches!(
            &result,
            Err(ProtocolError::PermissionDenied(_)
                | ProtocolError::AuthKeyDuplicated
                | ProtocolError::PasswordRequired
                | ProtocolError::SignUpRequired
                | ProtocolError::InvalidCode
                | ProtocolError::InvalidPassword { .. }
                | ProtocolError::InvalidInput(_)
                | ProtocolError::NotFound(_)
                | ProtocolError::FloodWait { .. }
                | ProtocolError::DcFloodWait { .. }
                | ProtocolError::SlowmodeWait { .. }
                | ProtocolError::FileReferenceExpired
                | ProtocolError::ForwardsRestricted
                | ProtocolError::DropAuthorForbidden)
        ) {
            uncertain.store(false, Ordering::Relaxed);
        }
        result
    })
    .await;
    let sent_ids = match send {
        Ok(ids) => ids,
        Err(err) if !uncertain.load(Ordering::Relaxed) => {
            // No send started or the server explicitly rejected it. A failed
            // --restart must not erase the previous attempt's receipt.
            if let Some(raw) = previous {
                engine
                    .storage()
                    .save_app_metadata(idem_key, &raw, now_unix_ms())
                    .await?;
            } else {
                engine
                    .storage()
                    .delete_app_metadata_if(idem_key, &pending)
                    .await?;
            }
            return Err(err);
        }
        Err(EngineError::Canceled) => return Err(EngineError::Canceled),
        Err(err) => {
            return Err(EngineError::InvalidResponse(format!(
                "delivery uncertain ({err}). Check the destination before using --restart"
            )));
        }
    };
    let delivery = super::verify_delivery(&sent_ids, batch.len());
    record.completed = delivery.is_ok();
    record.sent_message_ids.clone_from(&sent_ids);
    let rec_json = serde_json::to_string(&record).map_err(|e| EngineError::Io(e.to_string()))?;
    engine
        .storage()
        .save_app_metadata(idem_key, &rec_json, now_unix_ms())
        .await
        .map_err(|err| EngineError::Storage(format!(
            "could not save the delivery receipt ({err}). Check the destination before using --restart"
        )))?;

    delivery?;
    Ok(sent_ids)
}

/// `--rm` bookkeeping for `.thumb` sidecars that several batches of one run may share.
#[derive(Default)]
struct ThumbRefs {
    /// Batches of the run still to release each canonical thumb path.
    counts: HashMap<PathBuf, usize>,
    /// Canonical thumb path to the file identity of this run's last confirmed send.
    sent_this_run: HashMap<PathBuf, FileIdentity>,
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
    /// deleted now. The last reference deletes it only when a batch of this run confirmed a
    /// send of *these exact bytes*: a batch skipped because an earlier run sent it
    /// (`sent == false`) compares its own fingerprint against the confirmed one, so a file
    /// replaced since that send is never removed unsent.
    fn release(&mut self, canon: &Path, identity: FileIdentity, sent: bool) -> bool {
        let Some(remaining) = self.counts.get_mut(canon) else {
            return false;
        };
        *remaining = remaining.saturating_sub(1);
        if sent {
            self.sent_this_run.insert(canon.to_path_buf(), identity);
        }
        *remaining == 0 && self.sent_this_run.remove(canon) == Some(identity)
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

    #[test]
    fn general_receipt_fallback_respects_the_latest_attempt() {
        let complete = r#"{"completed":true,"sent_message_ids":[17]}"#;
        let pending = r#"{"completed":false,"sent_message_ids":[]}"#;
        for (current, old, completed) in [
            (None, complete, true),
            (None, pending, false),
            (Some(pending), complete, false),
            (Some(complete), pending, true),
            (Some(complete), "{", true),
        ] {
            let record =
                UploadIdemRecord::matching([current.map(String::from), Some(old.into())], &[])
                    .expect("valid receipt")
                    .expect("matching receipt");
            assert_eq!(record.completed, completed);
        }
        assert!(UploadIdemRecord::matching([None, Some("{".into())], &[]).is_err());
    }

    /// Receipts written before content fingerprints existed keep suppressing duplicate sends
    /// but must never authorize `--rm` on bytes that were never hashed.
    #[test]
    fn legacy_receipts_never_authorize_removal() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file_path = tmp.path().join("clip.bin");
        std::fs::write(&file_path, b"payload").expect("write");
        let mut item = prepare_upload_item(
            collect_upload_files(&[file_path], &[], &[])
                .expect("collect")
                .pop()
                .expect("file"),
            false,
        )
        .expect("prepare");
        let prior: UploadIdemRecord = serde_json::from_value(serde_json::json!({
            "completed": true,
            "sent_message_ids": [1],
            "source_identities": [item.file.identity],
        }))
        .expect("legacy record");
        assert!(prior.source_identities[0].sha256.is_none());
        item.file
            .identity
            .fingerprint(&item.file.canon_path, None, None)
            .expect("fingerprint");
        let batch = vec![item];
        assert!(prior.matches_content(&batch));
        let mut thumbs = ThumbRefs::default();
        let mut would_remove = Vec::new();
        preview_removals(&batch, Some(&prior), &mut thumbs, &mut would_remove);
        assert!(would_remove.is_empty());
    }

    /// Two batches share one `.thumb` sidecar: batch one sends it, batch two is skipped by a
    /// legacy receipt. When the thumb file was replaced in place between discovery and the
    /// skipped batch's fingerprint, the last release must not authorize deleting bytes that
    /// were never sent.
    #[test]
    fn shared_thumb_skip_cannot_remove_unsent_replacement() {
        use std::io::Write as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("d.bin"), b"data").expect("write");
        std::fs::write(tmp.path().join("d.dat"), b"data").expect("write");
        let thumb_path = tmp.path().join("d.thumb");
        let original_thumb = [0xff, 0xd8, 0xff, 0xe0, 0, 16, 0xff, 0xd9];
        std::fs::write(&thumb_path, original_thumb).expect("write thumb");
        let mut batches: Vec<Vec<_>> = collect_upload_files(&[tmp.path().into()], &[], &[])
            .expect("discover")
            .into_iter()
            .map(|f| vec![prepare_upload_item(f, false).expect("prepare")])
            .collect();
        assert_eq!(batches.len(), 2);
        let mut refs = ThumbRefs::from_batches(&batches);

        let first = batches[0][0].thumb.as_mut().expect("thumb");
        first
            .identity
            .fingerprint(&first.canon_path, None, None)
            .expect("fingerprint first thumb");
        let original_mtime = std::fs::metadata(&thumb_path)
            .expect("meta")
            .modified()
            .expect("mtime");
        // The first batch sent the thumb; its reference stays while the second batch holds one.
        assert!(!refs.release(&first.canon_path, first.identity, true));

        // Same-length in-place replacement with the original mtime restored.
        let replacement_thumb = [0xff, 0xd8, 0xff, 0xe0, 0, 17, 0xff, 0xd9];
        let mut file = std::fs::File::options()
            .write(true)
            .open(&thumb_path)
            .expect("open thumb");
        file.write_all(&replacement_thumb).expect("replace");
        file.set_modified(original_mtime).expect("restore mtime");
        drop(file);

        let (second_canon, second_identity) = {
            let second = batches[1][0].thumb.as_mut().expect("thumb");
            second
                .identity
                .fingerprint(&second.canon_path, None, None)
                .expect("fingerprint second thumb");
            (second.canon_path.clone(), second.identity)
        };
        let legacy: UploadIdemRecord = serde_json::from_value(serde_json::json!({
            "completed": true,
            "sent_message_ids": [42],
        }))
        .expect("legacy record");
        assert!(legacy.matches_content(&batches[1]));
        assert!(
            !refs.release(&second_canon, second_identity, false),
            "skipped batch must not authorize a changed thumb"
        );

        // For an unchanged thumb, only the batch with a prior receipt is hashed in preview.
        let original_digest = batches[0][0].thumb.as_ref().expect("thumb").identity.sha256;
        batches[1][0].thumb.as_mut().expect("thumb").identity.sha256 = original_digest;
        batches[0][0].thumb.as_mut().expect("thumb").identity.sha256 = None;
        let mut preview_refs = ThumbRefs::from_batches(&batches);
        let mut would_remove = Vec::new();
        preview_removals(&batches[0], None, &mut preview_refs, &mut would_remove);
        preview_removals(
            &batches[1],
            Some(&legacy),
            &mut preview_refs,
            &mut would_remove,
        );
        assert_eq!(
            would_remove.iter().filter(|p| **p == thumb_path).count(),
            1,
            "shared thumb should be listed exactly once: {would_remove:?}"
        );
    }
}
