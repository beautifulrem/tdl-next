mod delivery;
mod discover;
mod plan;
mod remove;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};
use tdl_core::Namespace;
use tdl_protocol::{MessageEntityData, PeerRefData};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::services::file_identity::FileIdentity;
use crate::services::plan::{PlanReceipt, TransferPlan, fingerprint};
use crate::services::{ExtensionFilter, html, resolve_peer_str};
use crate::transfer_lock::ItemLockMode;
use delivery::upload_and_send_batch;
use discover::{
    PreparedUploadItem, UploadKind, collect_upload_files, group_upload_batches, prepare_upload_item,
};
use plan::{BatchMode, PlannedBatch, UploadIdemRecord, plan_batch};
use remove::{DeliveryScope, Removal, pending_sources, remove_batch};

/// Headless options for `EngineHandle::submit_upload`.
#[derive(Debug, Clone, Default)]
pub struct UploadOptions {
    pub expected_plan: Option<TransferPlan>,
    /// Include source and thumbnail content in a reusable preview.
    pub fingerprint_preview: bool,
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
    pub plan: Option<TransferPlan>,
    pub receipt: Option<PlanReceipt>,
    pub uploaded: Vec<UploadedItemResult>,
    pub skipped_idempotent: usize,
    pub removed_files: Vec<PathBuf>,
    /// Files the requested batches would remove on success (preview only).
    pub would_remove_files: Vec<PathBuf>,
    pub recovery: UploadRecovery,
}

/// Pending cleanup details shared by saved plans and execution receipts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UploadRecovery {
    /// Recovery paths that differ from the paths in the original upload receipt.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub cleanup_sources: BTreeMap<String, String>,
    /// Staged replacements and the vacant source paths they return to.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub restorations: BTreeMap<String, String>,
    /// Restorations blocked by an occupied name or an unverified directory.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub blocked_restorations: BTreeMap<String, String>,
    /// Verified deletions by an earlier interrupted cleanup.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub previously_removed_files: Vec<String>,
    /// Replacements restored before an earlier cleanup was acknowledged.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub previously_restored_files: Vec<String>,
    /// Original inputs no longer identifiable when resuming a recorded cleanup.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unconfirmed_removals: Vec<String>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
}

pub(crate) async fn submit_upload(
    engine: &EngineHandle,
    opts: UploadOptions,
    cancel: CancelToken,
    preview: Option<&mut Vec<UploadPreviewItem>>,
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
    let extensions = ExtensionFilter::new(&opts.include_exts, &opts.exclude_exts)?;
    // Checked runs must not finish unrelated removals left by an earlier invocation.
    let mode = match (&preview, &opts.expected_plan, opts.fingerprint_preview) {
        (Some(_), _, true) => BatchMode::Snapshot,
        (Some(_), _, false) => BatchMode::Preview,
        (None, Some(_), _) => BatchMode::Preflight,
        (None, None, _) => BatchMode::Execute,
    };
    // Only a plan can authorize checked cleanup. Ordinary previews must
    // still discover the same fresh files as an ordinary upload.
    let removal_prefix = if opts.remove && mode.checked() {
        let prefix = remove::checked::prefix(engine, &opts)?;
        if let Some(summary) =
            remove::checked::resume(engine, &opts, mode, &prefix, &cancel).await?
        {
            return Ok(summary);
        }
        Some(prefix)
    } else {
        None
    };
    if let Some(expected) = &opts.expected_plan {
        expected.check_upload_allowed()?;
    }
    let target_peer = resolve_peer_str(engine, opts.chat.as_deref().unwrap_or(""), &cancel).await?;
    let raw_caption = opts.caption.as_deref().unwrap_or("");
    let delivery = DeliveryScope::new(engine, &target_peer, topic_id, raw_caption);
    // An album may include a file another run sends on its own. Coordinate
    // before reading cleanup journals, through the final receipt and removal.
    let _album_lock = if preview.is_none() {
        let access = if opts.group {
            ItemLockMode::Exclusive
        } else {
            ItemLockMode::Shared
        };
        plan::acquire_upload_idem_lock(engine, &delivery.destination, access, &cancel).await?
    } else {
        None
    };
    let (caption, caption_entities) = if !raw_caption.trim().is_empty() {
        html::parse_telegram_html(raw_caption)?
    } else {
        (String::new(), Vec::new())
    };

    let mut batch_ctx = UploadBatchCtx {
        mode,
        removal_prefix: removal_prefix.as_deref(),
        delivery,
        namespace: &opts.namespace,
        raw_caption,
        remove: opts.remove,
        group: opts.group,
        target_peer: &target_peer,
        topic_id,
        caption: &caption,
        caption_entities: &caption_entities,
        restart: opts.restart,
    };
    let mut summary = UploadSummary::default();
    let pending = match pending_sources(engine, &batch_ctx, &opts, &mut summary, &cancel).await {
        Ok(files) => files,
        Err(err) => return summary.finish(Err(err)),
    };
    let mut delivery = batch_ctx.delivery;
    let token = cancel.clone();
    let recovered =
        summary.skipped_idempotent != 0 || summary.recovery != UploadRecovery::default();
    let prepared = tokio::task::spawn_blocking(move || {
        let preflight = mode == BatchMode::Preflight;
        let mut paths = opts.paths;
        if !pending.handled.is_empty() {
            paths.retain(|path| {
                !remove::legacy::missing_source(path).is_some_and(|p| pending.handled.contains(&p))
            });
        }
        let protected = |path: &Path| {
            !pending.handled.is_empty() && path.ancestors().any(|p| pending.handled.contains(p))
        };
        let mut items = collect_upload_files(&paths, &extensions, preflight)?
            .into_iter()
            // A retry that acknowledges a completed restoration must not
            // immediately send the replacement and apply --rm to it.
            .filter(|file| !protected(&file.canon_path))
            .map(|file| {
                if token.is_cancelled() {
                    return Err(EngineError::Canceled);
                }
                let item = prepare_upload_item(file, opts.photo, preflight)?;
                if let Some(thumb) = &item.thumb
                    && protected(&thumb.canon_path)
                {
                    return Err(EngineError::InvalidInput(format!(
                        "review the restored thumbnail '{}' before retrying the upload",
                        thumb.path.display()
                    )));
                }
                Ok(item)
            })
            .collect::<Result<Vec<_>, _>>()?;
        // A saved plan needs the empty inventory to report which files disappeared.
        if items.is_empty() && !recovered && !preflight {
            return Err(EngineError::InvalidInput(
                "no eligible files found to upload".to_string(),
            ));
        }
        if !opts.restart {
            delivery.mark_delivered(&mut items, pending.entries, mode, &token)?;
        }
        Ok::<_, EngineError>((items, delivery))
    })
    .await
    .map_err(|e| EngineError::Io(format!("upload item preparation task panicked: {e}")))
    .flatten();
    let (prepared, delivery) = match prepared {
        Ok(items) => items,
        Err(err) => return summary.finish(Err(err)),
    };

    batch_ctx.delivery = delivery;

    run_batches(
        engine,
        batch_ctx,
        summary,
        prepared,
        preview,
        opts.expected_plan,
        &cancel,
    )
    .await
}

// Keep receipt indices intact. Only inputs without a receipt can be regrouped.
async fn take_recorded(
    engine: &EngineHandle,
    ctx: &mut UploadBatchCtx<'_>,
    items: &mut Vec<PreparedUploadItem>,
    group: bool,
    cancel: &CancelToken,
) -> Result<Vec<Vec<PreparedUploadItem>>, EngineError> {
    let original = items.iter().any(|i| i.cleanup_pending);
    let mut recorded = Vec::new();
    for batch in group_upload_batches(std::mem::take(items), group) {
        let prior = plan_batch(engine, ctx, batch, BatchMode::Preview, cancel).await?;
        let Some(receipt) = prior.receipt else {
            items.extend(prior.files);
            continue;
        };
        let pending = &mut ctx.delivery.pending_batches;
        let key = prior.files.iter().find_map(|i| pending.get(&i.file.path));
        if key.is_some_and(|k| *k != prior.idem_key) {
            return Err(plan::incomplete_delivery());
        }
        if !receipt.completed && key.is_none() {
            // An independent single will be checked under its own lock. An
            // overlapping album could hide that turn, so keep its cutoff.
            let single = !ctx.group && prior.files.len() == 1 && receipt.standalone;
            let independent = single && !prior.files[0].receipt_required;
            if original && !independent {
                if ctx.delivery.unconfirmed_from.is_none() {
                    let start = receipt
                        .pending_start(engine, ctx, items, &recorded, &prior.files[0])
                        .await?;
                    ctx.delivery.unconfirmed_from = Some(start);
                }
            } else if group || single {
                pending.extend(
                    prior
                        .files
                        .iter()
                        .map(|i| (i.file.path.clone(), prior.idem_key.clone())),
                );
            }
        }
        recorded.push(prior.files);
    }
    Ok(recorded)
}

async fn group_remaining(
    engine: &EngineHandle,
    ctx: &mut UploadBatchCtx<'_>,
    mut items: Vec<PreparedUploadItem>,
    cancel: &CancelToken,
) -> Result<Vec<Vec<PreparedUploadItem>>, EngineError> {
    // Filtering held files can shift every album boundary. Check both complete
    // layouts before a later single-file receipt can split either album.
    let held: Vec<_> = items.extract_if(.., |i| i.cleanup_pending).collect();
    let mut delivered = take_recorded(engine, ctx, &mut items, true, cancel).await?;
    for item in delivered.iter_mut().flatten() {
        item.receipt_required = true;
    }
    // Rebuild discovery order without copying the still-fresh files.
    items.extend(held);
    items.extend(delivered.iter().flatten().cloned());
    items.sort_by(|a, b| a.file.path.cmp(&b.file.path));
    let original = take_recorded(engine, ctx, &mut items, true, cancel).await?;
    // Prefer the original layout if it accounts for every filtered delivery.
    // Each source then has one complete receipt for removal.
    if items.iter().all(|i| !i.receipt_required) {
        delivered.clear();
    }
    let mut batches = Vec::new();
    for mut batch in original {
        let count = batch.len();
        let unverified = batch.iter().any(|i| {
            i.file.identity.sha256.is_none() || (i.thumb.is_some() && i.thumb_digest().is_none())
        });
        if !delivered.is_empty() {
            batch.retain(|i| !i.receipt_required);
        }
        if batch.len() == count {
            batches.push(batch);
            continue;
        }
        // Deleting the shared member would hide the fragment's only receipt
        // on the next retry. Held files have their own cleanup journal.
        let needs_receipt = batch.iter().any(|i| !i.cleanup_pending);
        if ctx.remove && needs_receipt {
            if ctx.mode == BatchMode::Preflight {
                return Err(EngineError::PlanChanged {
                    phase: "preflight",
                    changes: json!([{"field":"would_remove_files","reason":"overlapping_album_receipts"}]),
                });
            }
            return Err(EngineError::InvalidInput(
                "overlapping album receipts prevent safe cleanup. Retry without --rm".into(),
            ));
        }
        // A failed probe cannot authorize skipping a fragment. Require
        // an independent receipt at its turn, or stop without sending it.
        if unverified && needs_receipt {
            batches.push(batch);
        } else {
            ctx.delivery.skipped.extend(batch);
        }
    }
    items.retain(|i| !i.receipt_required);
    batches.extend(delivered);
    let earlier = plan::take_previous_albums(engine, ctx, &mut items, &batches, cancel).await?;
    batches.extend(earlier);
    // Preserve album slots before an uncertain delivery. Otherwise fresh
    // files can still be grouped across held or individually sent members.
    let mut remaining = if ctx.group && ctx.delivery.unconfirmed_from.is_some() {
        group_upload_batches(items, true)
    } else {
        vec![items]
    };
    for items in &mut remaining {
        ctx.delivery
            .skipped
            .extend(items.extract_if(.., |i| i.cleanup_pending));
        batches.extend(take_recorded(engine, ctx, items, false, cancel).await?);
        if !ctx.group {
            batches.extend(take_recorded(engine, ctx, items, true, cancel).await?);
        }
    }
    for item in batches.iter_mut().flatten() {
        item.receipt_required = true;
    }
    for items in remaining {
        batches.extend(group_upload_batches(items, ctx.group));
    }
    batches.sort_by(|a, b| a[0].file.path.cmp(&b[0].file.path));
    Ok(batches)
}

async fn run_batches(
    engine: &EngineHandle,
    mut batch_ctx: UploadBatchCtx<'_>,
    mut summary: UploadSummary,
    items: Vec<PreparedUploadItem>,
    preview: Option<&mut Vec<UploadPreviewItem>>,
    expected: Option<TransferPlan>,
    cancel: &CancelToken,
) -> Result<UploadSummary, EngineError> {
    let unresolved = &batch_ctx.delivery.unresolved;
    let regroup = items
        .iter()
        .any(|item| item.cleanup_pending || unresolved.contains_key(&item.file.canon_path));
    // A held member still needs its thumbnail even if it leaves the batch.
    let mut thumbs = if batch_ctx.remove {
        ThumbRefs::from_items(&items)
    } else {
        ThumbRefs::default()
    };
    let batches = if regroup {
        match group_remaining(engine, &mut batch_ctx, items, cancel).await {
            Ok(batches) => batches,
            Err(err) => return summary.finish(Err(err)),
        }
    } else {
        group_upload_batches(items, batch_ctx.group)
    };
    // Ordinary uploads only fingerprint and lock one batch at a time.
    if batch_ctx.mode == BatchMode::Execute {
        summary.skipped_idempotent += batch_ctx.delivery.skipped.len();
        let result = async {
            let cutoff = &batch_ctx.delivery.unconfirmed_from;
            for batch in batches {
                // A reconstructed album can span the cutoff and still sort
                // ahead of independent files. Leave the whole album alone.
                if let Some(first) = cutoff
                    && batch.iter().any(|i| i.file.path >= *first)
                {
                    continue;
                }
                let plan =
                    plan_batch(engine, &batch_ctx, batch, BatchMode::Execute, cancel).await?;
                execute_batch(engine, &batch_ctx, plan, &mut thumbs, &mut summary, cancel).await?;
            }
            if cutoff.is_some() {
                return Err(plan::incomplete_delivery());
            }
            Ok(())
        }
        .await;
        return summary.finish(result);
    }

    let view = inspect_batches(engine, &batch_ctx, batches, &mut thumbs.clone(), cancel).await?;
    if let Some(output) = preview {
        *output = view.items;
        return Ok(view.summary);
    }
    view.execute(
        engine,
        &batch_ctx,
        expected.expect("checked upload"),
        &mut thumbs,
        cancel,
    )
    .await
}

#[derive(Default)]
struct UploadPreview {
    items: Vec<UploadPreviewItem>,
    summary: UploadSummary,
    batches: Vec<PlannedBatch>,
}

impl UploadSummary {
    fn finish(self, result: Result<(), EngineError>) -> Result<Self, EngineError> {
        match result {
            Ok(()) => Ok(self),
            Err(error)
                if self.uploaded.is_empty()
                    && self.removed_files.is_empty()
                    && self.recovery == UploadRecovery::default() =>
            {
                Err(error)
            }
            Err(source) => Err(EngineError::PartialUpload {
                source: Box::new(source),
                summary: Box::new(self),
            }),
        }
    }

    /// Fields shared by the lightweight listing and the reusable upload plan.
    pub fn inventory(&self, items: &[UploadPreviewItem], remove: bool, restart: bool) -> Value {
        let mut listing = json!(self.recovery);
        listing["dry_run"] = true.into();
        listing["dry_run_count"] = items.len().into();
        listing["dry_run_items"] = json!(items);
        listing["skipped_idempotent"] = self.skipped_idempotent.into();
        listing["remove_requested"] = remove.into();
        listing["would_remove_count"] = self.would_remove_files.len().into();
        listing["would_remove_files"] = self
            .would_remove_files
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        listing["restart"] = restart.into();
        listing
    }
}

impl UploadPreview {
    fn snapshot(
        &self,
        engine: &EngineHandle,
        caption: &str,
        remove: bool,
        restart: bool,
        skipped: &[UploadPreviewItem],
        cleanup_id: Option<String>,
    ) -> TransferPlan {
        let mut doc = self.summary.inventory(&self.items, remove, restart);
        doc["skipped_items"] = json!(skipped);
        doc["caption_id"] = fingerprint(caption).into();
        if let Some(id) = cleanup_id {
            doc["cleanup_id"] = id.into();
        }
        TransferPlan::new(engine, "upload", doc)
    }

    async fn execute(
        self,
        engine: &EngineHandle,
        ctx: &UploadBatchCtx<'_>,
        expected: TransferPlan,
        thumbs: &mut ThumbRefs,
        cancel: &CancelToken,
    ) -> Result<UploadSummary, EngineError> {
        let current = self.summary.plan.expect("upload preflight");
        let (receipt, _locks) = expected.begin(current, engine, cancel).await?;
        #[cfg(any(unix, windows))]
        remove::checked::check_volume(engine, self.summary.would_remove_files, cancel).await?;
        let mut summary = UploadSummary {
            receipt: Some(receipt),
            skipped_idempotent: ctx.delivery.skipped.len(),
            ..Default::default()
        };
        let result = async {
            for mut plan in self.batches {
                plan.lock_checked(engine, ctx, cancel).await?;
                execute_batch(engine, ctx, plan, thumbs, &mut summary, cancel).await?;
            }
            Ok(())
        }
        .await;
        summary.finish(result)
    }
}

async fn inspect_batches(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    batches: Vec<Vec<PreparedUploadItem>>,
    thumbs: &mut ThumbRefs,
    cancel: &CancelToken,
) -> Result<UploadPreview, EngineError> {
    let mut view = UploadPreview::default();
    let summary = &mut view.summary;
    let mut skipped: Vec<_> = ctx
        .delivery
        .skipped
        .iter()
        .enumerate()
        .map(|(index, item)| UploadPreviewItem::new(ctx, item, index))
        .collect();
    for (index, batch) in batches.into_iter().enumerate() {
        let plan = plan_batch(engine, ctx, batch, ctx.mode, cancel).await?;
        if ctx.remove {
            preview_removals(
                &plan.files,
                plan.receipt.as_ref(),
                thumbs,
                &mut summary.would_remove_files,
            );
        }
        let output = if plan.receipt.is_some() {
            &mut skipped
        } else {
            &mut view.items
        };
        output.extend(
            plan.files
                .iter()
                .map(|item| UploadPreviewItem::new(ctx, item, index)),
        );
        if ctx.mode == BatchMode::Preflight {
            view.batches.push(plan);
        }
    }
    summary.skipped_idempotent = skipped.len();
    if ctx.mode != BatchMode::Preview {
        view.summary.plan = Some(view.snapshot(
            engine,
            ctx.raw_caption,
            ctx.remove,
            ctx.restart,
            &skipped,
            None,
        ));
    }
    Ok(view)
}

struct UploadBatchCtx<'a> {
    mode: BatchMode,
    removal_prefix: Option<&'a str>,
    delivery: DeliveryScope,
    namespace: &'a Namespace,
    raw_caption: &'a str,
    remove: bool,
    group: bool,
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
        if item.cleanup_pending {
            continue;
        }
        if prior.is_none_or(|rec| {
            rec.source_identities.len() == batch.len()
                && rec.source_identities[i].sha256.is_some()
                && rec.source_identities[i] == item.file.identity
        }) {
            files.push(Removal {
                file: &item.file,
                thumb_digest: item.thumb_digest(),
                photo: item.kind.is_photo(),
            });
        }
    }
    for thumb in batch
        .iter()
        .filter(|item| !item.cleanup_pending)
        .filter_map(|item| item.thumb.as_ref())
    {
        // Fresh previews have no digest, so model all references by discovery identity.
        let mut identity = thumb.identity;
        if preview {
            identity.sha256 = None;
        }
        if thumbs.release(&thumb.canon_path, identity, prior.is_none()) {
            files.push(Removal {
                file: thumb,
                thumb_digest: None,
                photo: false,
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
            .map(|item| item.file.path.clone()),
    );
}

async fn execute_batch(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    mut plan: PlannedBatch,
    thumbs: &mut ThumbRefs,
    summary: &mut UploadSummary,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    if plan.receipt.is_some() {
        summary.skipped_idempotent += plan.files.len();
    } else if plan.files.iter().any(|item| item.receipt_required) {
        // This album was retained only to check a prior delivery.
        return Err(EngineError::Integrity(
            "album changed while cleanup was pending. Retry to regroup the remaining files".into(),
        ));
    } else {
        upload_and_send_batch(engine, ctx, &mut plan, summary, cancel).await?;
    }

    if ctx.remove {
        let removals = batch_removals(&plan.files, plan.receipt.as_ref(), thumbs, false);
        remove_batch(engine, removals, ctx, summary, cancel).await?;
    }
    Ok(())
}

impl UploadPreviewItem {
    fn new(ctx: &UploadBatchCtx<'_>, item: &PreparedUploadItem, batch_index: usize) -> Self {
        let identity = |file: &discover::UploadFile| {
            (tdl_storage::encode_path(&file.canon_path), file.identity)
        };
        Self {
            source_id: (ctx.mode != BatchMode::Preview).then(|| {
                let inputs = (identity(&item.file), item.thumb.as_ref().map(identity));
                match item.file.removal_parent {
                    Some(parent) => fingerprint((
                        inputs,
                        parent,
                        item.thumb.as_ref().and_then(|t| t.removal_parent),
                    )),
                    None => fingerprint(inputs),
                }
            }),
            source_path: item.file.path.clone(),
            total_bytes: item.file.identity.size,
            target_peer_id: ctx.target_peer.id,
            target_peer_kind: ctx.target_peer.kind.as_str(),
            topic_id: ctx.topic_id,
            batch: batch_index + 1,
            kind: match item.kind {
                UploadKind::Photo => "photo",
                UploadKind::Video(_) => "video",
                UploadKind::Audio(_) => "audio",
                UploadKind::Document => "document",
            },
            thumb_path: item.thumb.as_ref().map(|t| t.path.display().to_string()),
        }
    }
}

/// `--rm` bookkeeping for `.thumb` sidecars that several batches of one run may share.
#[derive(Clone, Default)]
struct ThumbRefs {
    /// Batches of the run still to release each canonical thumb path.
    counts: HashMap<PathBuf, usize>,
    /// Canonical thumb path to the file identity of this run's last confirmed send.
    sent_this_run: HashMap<PathBuf, FileIdentity>,
}

impl ThumbRefs {
    fn from_items(items: &[PreparedUploadItem]) -> Self {
        let mut thumbs = Self::default();
        for canon in items
            .iter()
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

    /// Receipts written before content fingerprints existed keep suppressing duplicate sends
    /// but must never authorize `--rm` on bytes that were never hashed.
    #[test]
    fn legacy_receipts_never_authorize_removal() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file_path = tmp.path().join("clip.bin");
        std::fs::write(&file_path, b"payload").expect("write");
        let mut item = prepare_upload_item(
            collect_upload_files(&[file_path], &ExtensionFilter::All, false)
                .expect("collect")
                .pop()
                .expect("file"),
            false,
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
        let items: Vec<_> =
            collect_upload_files(&[tmp.path().into()], &ExtensionFilter::All, false)
                .expect("discover")
                .into_iter()
                .map(|f| prepare_upload_item(f, false, false).expect("prepare"))
                .collect();
        let mut refs = ThumbRefs::from_items(&items);
        let mut preview_refs = refs.clone();
        let mut batches = group_upload_batches(items, false);
        assert_eq!(batches.len(), 2);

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
