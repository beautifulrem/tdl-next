mod delivery;
mod discover;
mod plan;
mod remove;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};
use tdl_core::Namespace;
use tdl_protocol::{MessageEntityData, PeerRefData, encode_hex_lower};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::services::file_identity::FileIdentity;
use crate::services::plan::{TransferPlan, fingerprint};
use crate::services::{ExtensionFilter, ensure_may_send, html, resolve_peer_str};
use delivery::upload_and_send_batch;
use discover::{
    PreparedUploadItem, UploadFile, UploadKind, collect_upload_files, group_upload_batches,
    prepare_upload_item, reject_data_dir_sources, reject_sources_outside,
};
use plan::{UploadIdemRecord, plan_batch};
use remove::{Removal, held_gone, pending_sources, remove_batch};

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
    /// Hash every input of a preview so that it yields a [`TransferPlan`].
    pub plan: bool,
    /// Stop before sending or removing anything unless a fresh preview matches this plan.
    pub expected_plan: Option<TransferPlan>,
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
    /// Files an earlier run already delivered, with the message IDs from that run.
    pub skipped: Vec<UploadedItemResult>,
    /// The run stopped before the last batch.
    pub incomplete: bool,
    pub skipped_idempotent: usize,
    pub removed_files: Vec<PathBuf>,
    /// Files the requested batches would remove on success (preview only).
    pub would_remove_files: Vec<PathBuf>,
    /// Files an earlier run already delivered (preview only).
    pub skipped_items: Vec<UploadPreviewItem>,
    /// The plan a preview produced with [`UploadOptions::plan`].
    pub plan: Option<TransferPlan>,
}

impl UploadSummary {
    /// The JSON listing of a preview.
    pub fn listing(&self, items: &[UploadPreviewItem], remove: bool, restart: bool) -> Value {
        json!({
            "dry_run": true,
            "dry_run_count": items.len(),
            "dry_run_items": items,
            "skipped_idempotent": self.skipped_idempotent,
            "remove_requested": remove,
            "would_remove_count": self.would_remove_files.len(),
            "would_remove_files": self.would_remove_files.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "restart": restart,
        })
    }

    fn transfer_plan(
        &self,
        engine: &EngineHandle,
        ctx: &UploadBatchCtx<'_>,
        items: &[UploadPreviewItem],
    ) -> TransferPlan {
        let mut doc = self.listing(items, ctx.remove, ctx.restart);
        doc["skipped_items"] = json!(self.skipped_items);
        doc["sources_id"] = json!(ctx.sources_id);
        doc["caption_id"] = fingerprint(ctx.raw_caption).into();
        TransferPlan::new(engine, ctx.namespace, "upload", doc)
    }
}

/// One planned upload as `EngineHandle::preview_upload` reports it, resolved without
/// sending media, writing task state, or removing sources.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
    /// Content digests, present in plans only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumb_sha256: Option<String>,
}

pub(crate) async fn submit_upload(
    engine: &EngineHandle,
    opts: UploadOptions,
    cancel: CancelToken,
    mut preview: Option<&mut Vec<UploadPreviewItem>>,
    summary: &mut UploadSummary,
) -> Result<(), EngineError> {
    if preview.is_none() {
        ensure_may_send(engine)?;
    }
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
    let extensions = ExtensionFilter::new(&opts.include_exts, &opts.exclude_exts)?;
    let checked = opts.expected_plan.is_some();
    let previewing = preview.is_some();
    // Finishing an earlier cleanup removes or restores files that no plan covers.
    let recover = !previewing && !checked;
    summary.incomplete = true;
    let removed = &mut summary.removed_files;
    let (pending, gone) = pending_sources(engine, previewing, recover, removed, &cancel).await?;

    let paths = opts.paths;
    let data_dir = engine.config().app.data_dir.clone();
    let allowed_dirs = engine.config().app.allowed_dirs.clone();
    let scan_cancel = cancel.clone();
    let discovered = tokio::task::spawn_blocking(move || {
        let (paths_for_scan, may_be_empty) =
            upload_paths_for_scan(paths, checked, &gone, &scan_cancel)?;
        let files = collect_upload_files(&paths_for_scan, &extensions, &scan_cancel)?;
        reject_data_dir_sources(&files, &data_dir)?;
        if let Some(allowed) = &allowed_dirs {
            reject_sources_outside(&files, allowed)?;
        }
        if files.is_empty() && !may_be_empty {
            return Err(EngineError::InvalidInput(
                "no eligible files found to upload".to_string(),
            ));
        }
        Ok(files)
    })
    .await
    .map_err(|e| EngineError::Io(format!("upload file discovery task panicked: {e}")))??;

    let target_peer = resolve_peer_str(engine, opts.chat.as_deref().unwrap_or(""), &cancel).await?;
    let raw_caption = opts.caption.as_deref().unwrap_or("");
    let (caption, caption_entities) = if !raw_caption.trim().is_empty() {
        html::parse_telegram_html(raw_caption)?
    } else {
        (String::new(), Vec::new())
    };

    let photo = opts.photo;
    let prepare_cancel = cancel.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        prepare_upload_files(discovered, photo, &prepare_cancel)
    })
    .await
    .map_err(|e| EngineError::Io(format!("upload item preparation task panicked: {e}")))??;

    let mut batches = group_upload_batches(prepared, opts.group);
    // Relative paths can name other files when run from another directory.
    let sources_id = (opts.plan || checked).then(|| {
        let paths: Vec<_> = batches
            .iter()
            .flatten()
            .flat_map(|item| std::iter::once(&item.file).chain(&item.thumb))
            .map(|file| file.canon_path.as_os_str().as_encoded_bytes())
            .collect();
        fingerprint(paths)
    });
    let batch_ctx = UploadBatchCtx {
        namespace: &opts.namespace,
        raw_caption,
        pending: &pending,
        remove: opts.remove,
        target_peer: &target_peer,
        topic_id,
        caption: &caption,
        caption_entities: &caption_entities,
        restart: opts.restart,
        sources_id,
    };

    if let Some(expected) = &opts.expected_plan {
        let mut items = Vec::new();
        let mut current = UploadSummary::default();
        process_batches(
            engine,
            &batch_ctx,
            &mut batches,
            Some(&mut items),
            &mut current,
            &cancel,
        )
        .await?;
        expected.approve(&current.transfer_plan(engine, &batch_ctx, &items))?;
    }
    process_batches(
        engine,
        &batch_ctx,
        &mut batches,
        preview.as_deref_mut(),
        summary,
        &cancel,
    )
    .await?;
    summary.incomplete = false;
    if opts.plan
        && let Some(items) = preview
    {
        summary.plan = Some(summary.transfer_plan(engine, &batch_ctx, items));
    }
    Ok(())
}

// A retry can name files whose removal just finished. When checking a plan,
// the comparison itself reports any missing files.
fn upload_paths_for_scan(
    paths: Vec<PathBuf>,
    checked: bool,
    gone: &[PathBuf],
    cancel: &CancelToken,
) -> Result<(Vec<PathBuf>, bool), EngineError> {
    if !checked && gone.is_empty() {
        return Ok((paths, false));
    }
    let mut remaining = Vec::with_capacity(paths.len());
    let mut may_be_empty = checked;
    for path in paths {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let optional = checked || held_gone(&path, gone);
        may_be_empty |= optional;
        if !optional || path.try_exists().unwrap_or(true) {
            remaining.push(path);
        }
    }
    Ok((remaining, may_be_empty))
}

fn prepare_upload_files(
    files: Vec<discover::DiscoveredFile>,
    photo: bool,
    cancel: &CancelToken,
) -> Result<Vec<PreparedUploadItem>, EngineError> {
    let mut prepared = Vec::with_capacity(files.len());
    let mut files = files.into_iter();
    // Recovery can leave no files. Check cancellation even before the first item.
    while !cancel.is_cancelled() {
        let Some(file) = files.next() else {
            return Ok(prepared);
        };
        prepared.push(prepare_upload_item(file, photo)?);
    }
    Err(EngineError::Canceled)
}

/// A preview leaves its file digests in `batches`, so the run that follows must read the
/// same content.
async fn process_batches(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    batches: &mut [Vec<PreparedUploadItem>],
    mut preview: Option<&mut Vec<UploadPreviewItem>>,
    summary: &mut UploadSummary,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    let mut thumbs = if ctx.remove {
        ThumbRefs::from_batches(batches)
    } else {
        ThumbRefs::default()
    };

    for (batch_index, batch) in batches.iter_mut().enumerate() {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let preview = preview.as_deref_mut().map(|items| (items, batch_index));
        process_batch(engine, ctx, batch, &mut thumbs, summary, preview, cancel).await?;
    }

    Ok(())
}

struct UploadBatchCtx<'a> {
    namespace: &'a Namespace,
    raw_caption: &'a str,
    pending: &'a HashMap<PathBuf, Vec<FileIdentity>>,
    remove: bool,
    target_peer: &'a PeerRefData,
    topic_id: Option<i32>,
    caption: &'a str,
    caption_entities: &'a [MessageEntityData],
    restart: bool,
    /// Digest of the canonical input paths. When set, previews hash file contents too.
    sources_id: Option<String>,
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

fn delivered_items(
    ctx: &UploadBatchCtx<'_>,
    batch: &[PreparedUploadItem],
    sent_ids: &[i32],
) -> impl Iterator<Item = UploadedItemResult> {
    batch.iter().map(|item| UploadedItemResult {
        source_path: item.file.path.clone(),
        thumb_path: item.thumb.as_ref().map(|t| t.path.clone()),
        target: ctx.target_peer.clone(),
        sent_message_ids: sent_ids.to_vec(),
    })
}

async fn process_batch(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    batch: &mut Vec<PreparedUploadItem>,
    thumbs: &mut ThumbRefs,
    summary: &mut UploadSummary,
    preview: Option<(&mut Vec<UploadPreviewItem>, usize)>,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    let mut plan = plan_batch(
        engine,
        ctx,
        std::mem::take(batch),
        preview.is_none(),
        cancel,
    )
    .await?;
    let prior = plan.receipt.as_ref();
    if prior.is_some() {
        summary.skipped_idempotent += plan.files.len();
    }
    match prior {
        _ if preview.is_some() => {}
        Some(receipt) => {
            let sent = delivered_items(ctx, &plan.files, &receipt.sent_message_ids);
            summary.skipped.extend(sent);
        }
        None => {
            let (key, files) = (&plan.idem_key, &mut plan.files);
            upload_and_send_batch(engine, ctx, key, files, &mut summary.uploaded, cancel).await?;
        }
    }

    if ctx.remove {
        if preview.is_some() {
            preview_removals(&plan.files, prior, thumbs, &mut summary.would_remove_files);
        } else {
            let removals = batch_removals(&plan.files, prior, thumbs, false);
            remove_batch(engine, removals, &mut summary.removed_files, cancel).await?;
        }
    }
    if let Some((items, batch_index)) = preview {
        let items = if prior.is_some() {
            &mut summary.skipped_items
        } else {
            items
        };
        let digest = |file: &UploadFile| {
            file.identity
                .sha256
                .filter(|_| ctx.sources_id.is_some())
                .map(|digest| encode_hex_lower(&digest))
        };
        items.extend(plan.files.iter().map(|item| UploadPreviewItem {
            source_sha256: digest(&item.file),
            thumb_sha256: item.thumb.as_ref().and_then(digest),
            source_path: item.file.path.clone(),
            total_bytes: item.file.identity.size,
            target_peer_id: ctx.target_peer.id,
            target_peer_kind: ctx.target_peer.kind.as_str(),
            topic_id: ctx.topic_id,
            batch: batch_index + 1,
            kind: match &item.kind {
                UploadKind::Photo => "photo",
                UploadKind::Video(_) => "video",
                UploadKind::Audio(_) => "audio",
                UploadKind::Document => "document",
            },
            thumb_path: item.thumb.as_ref().map(|t| t.path.display().to_string()),
        }));
        *batch = plan.files;
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_after_recovery_is_observed_even_with_no_files_left() {
        let cancel = CancelToken::new();
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = vec![tmp.path().join("removed")];
        let (remaining, may_be_empty) =
            upload_paths_for_scan(paths.clone(), true, &[], &cancel).expect("check plan");
        assert!(remaining.is_empty() && may_be_empty);
        assert!(prepare_upload_files(Vec::new(), false, &cancel).is_ok());
        cancel.cancel();
        assert!(matches!(
            upload_paths_for_scan(paths, true, &[], &cancel),
            Err(EngineError::Canceled)
        ));
        assert!(matches!(
            prepare_upload_files(Vec::new(), false, &cancel),
            Err(EngineError::Canceled)
        ));
    }

    /// Receipts written before content fingerprints existed keep suppressing duplicate sends
    /// but must never authorize `--rm` on bytes that were never hashed.
    #[test]
    fn legacy_receipts_never_authorize_removal() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file_path = tmp.path().join("clip.bin");
        std::fs::write(&file_path, b"payload").expect("write");
        let mut item = prepare_upload_item(
            collect_upload_files(&[file_path], &ExtensionFilter::All, &CancelToken::new())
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
        let mut batches: Vec<Vec<_>> = collect_upload_files(
            &[tmp.path().into()],
            &ExtensionFilter::All,
            &CancelToken::new(),
        )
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
