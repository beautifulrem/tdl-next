//! Upload identity, receipt compatibility and per-batch lock lifetime.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tdl_core::Namespace;
use tdl_protocol::{PeerRefData, encode_hex_lower};

use super::{PreparedUploadItem, UploadBatchCtx};
use crate::scheduler::select_upload_part_size;
use crate::services::file_identity::{FileIdentity, OsIdentity, metadata};
use crate::services::plan::fingerprint;
use crate::services::{MAX_GROUP_SIZE, peer_kind_tag, verify_delivery};
use crate::transfer_lock::{ItemLock, ItemLockMode, acquire_item_lock, transfer_lock_path};
use crate::{CancelToken, EngineError, EngineHandle};

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct UploadIdemRecord {
    pub(super) completed: bool,
    pub(super) sent_message_ids: Vec<i32>,
    #[serde(default)]
    pub(super) source_identities: Vec<FileIdentity>,
    #[serde(default)]
    pub(super) thumb_digests: Vec<Option<[u8; 32]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) album_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) member_ids: Option<Vec<String>>,
    // This pending send did not follow an earlier grouped delivery.
    // Older receipts give no such guarantee.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) standalone: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) superseded_legacy: Option<String>,
}

type Receipts = [Option<(String, i64)>; 2];

impl UploadBatchCtx<'_> {
    pub(super) fn album_scope(&self) -> String {
        fingerprint((&self.delivery.destination, self.raw_caption))
    }

    fn idem_key(&self, batch: &[PreparedUploadItem]) -> String {
        compute_upload_idem_key(
            self.namespace,
            self.target_peer,
            effective_topic(self.topic_id),
            self.raw_caption,
            batch,
        )
    }
}

impl UploadIdemRecord {
    pub(super) fn matching(
        [shared, legacy]: Receipts,
        batch: &[PreparedUploadItem],
        fingerprinted: bool,
    ) -> Result<Option<Self>, EngineError> {
        let decode = |row: Option<(String, i64)>| {
            row.map(|(raw, _)| Self::decode(&raw, batch))
                .transpose()
                .map(|record| record.filter(|r| !fingerprinted || r.matches_content(batch)))
        };
        let Some(current) = decode(shared)? else {
            return decode(legacy);
        };
        // Wall clocks can move backwards. Only a confirmed send that saw
        // this exact General row can supersede its pending delivery.
        if !current.completed || current.superseded_legacy == legacy.as_ref().map(fingerprint) {
            return Ok(Some(current));
        }
        Ok(Some(
            decode(legacy)?.filter(|r| !r.completed).unwrap_or(current),
        ))
    }

    fn decode(raw: &str, batch: &[PreparedUploadItem]) -> Result<Self, EngineError> {
        let invalid = || {
            EngineError::Storage(
                "invalid saved upload receipt. Check the destination before using --restart".into(),
            )
        };
        let mut receipt: Self = serde_json::from_str(raw).map_err(|_| invalid())?;
        // Early receipts could mark an incomplete album as delivered.
        receipt.completed =
            receipt.completed && verify_delivery(&receipt.sent_message_ids, batch.len()).is_ok();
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
    pub(super) fn matches_content(&self, batch: &[PreparedUploadItem]) -> bool {
        if self.source_identities.iter().all(|id| id.sha256.is_none()) {
            return true;
        }
        self.source_identities.len() == batch.len()
            && self
                .source_identities
                .iter()
                .zip(batch)
                .all(|(id, i)| id.sha256.is_some() && id.sha256 == i.file.identity.sha256)
            && self
                .thumb_digests
                .iter()
                .copied()
                .eq(batch.iter().map(PreparedUploadItem::thumb_digest))
    }
}

fn compute_upload_idem_key(
    ns: &Namespace,
    target: &PeerRefData,
    topic_id: Option<i32>,
    caption: &str,
    batch: &[PreparedUploadItem],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(ns.as_str().as_bytes());
    hasher.update([0u8]);
    for (idx, item) in batch.iter().enumerate() {
        hash_idem_path(&mut hasher, &item.file.canon_path);
        item.file.identity.hash_metadata(&mut hasher);
        hasher.update([peer_kind_tag(target.kind)]);
        hasher.update(target.id.to_le_bytes());
        hasher.update(topic_id.unwrap_or(0).to_le_bytes());
        hasher.update([u8::from(item.kind.is_photo())]);
        hasher.update((item.stem.len() as u64).to_le_bytes());
        hasher.update(item.stem.as_bytes());
        if idx == 0 {
            hasher.update((caption.len() as u64).to_le_bytes());
            hasher.update(caption.as_bytes());
        }
        if let Some(ref thumb) = item.thumb {
            hasher.update([1u8]);
            hash_idem_path(&mut hasher, &thumb.canon_path);
            thumb.identity.hash_metadata(&mut hasher);
        } else {
            hasher.update([0u8]);
        }
        hasher.update([0xffu8]);
    }
    let hex = encode_hex_lower(&hasher.finalize());
    format!("upload_idem:{}:{hex}", ns.as_str())
}

fn hash_idem_path(hasher: &mut Sha256, path: &Path) {
    let bytes = path.as_os_str().as_encoded_bytes();
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

pub(super) async fn acquire_upload_idem_lock(
    engine: &EngineHandle,
    idem_key: &str,
    mode: ItemLockMode,
    cancel: &CancelToken,
) -> Result<Option<ItemLock>, EngineError> {
    let Some(base) = transfer_lock_path(engine.storage(), engine.config()) else {
        return Ok(None);
    };
    let digest = Sha256::digest(idem_key.as_bytes());
    let lock_path = base.with_file_name(format!("tdln.upload.{}.lock", encode_hex_lower(&digest)));
    acquire_item_lock(&lock_path, mode, cancel).await.map(Some)
}

pub(super) struct PlannedBatch {
    pub(super) files: Vec<PreparedUploadItem>,
    pub(super) idem_key: String,
    pub(super) receipt: Option<UploadIdemRecord>,
    // Keep the lock until both the receipt and any removals are settled.
    _lock: Option<ItemLock>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BatchMode {
    Preview,
    Snapshot,
    Preflight,
    Execute,
}

pub(super) fn incomplete_delivery() -> EngineError {
    EngineError::InvalidResponse(
        "previous upload has incomplete delivery confirmation; check the destination before using --restart".into(),
    )
}

impl BatchMode {
    pub(super) fn checked(self) -> bool {
        matches!(self, Self::Snapshot | Self::Preflight)
    }

    fn probing(self, ctx: &UploadBatchCtx<'_>) -> bool {
        self == Self::Preview && ctx.mode == Self::Execute
    }
}

// General and an implicit group post share the same delivery identity.
pub(super) fn effective_topic(topic: Option<i32>) -> Option<i32> {
    topic.filter(|&id| id > 1)
}

// Older versions stored explicit --topic 1 under its own key.
pub(super) fn legacy_key(ctx: &UploadBatchCtx<'_>, batch: &[PreparedUploadItem]) -> Option<String> {
    effective_topic(ctx.topic_id).is_none().then(|| {
        compute_upload_idem_key(
            ctx.namespace,
            ctx.target_peer,
            Some(1),
            ctx.raw_caption,
            batch,
        )
    })
}

async fn read_receipts(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    idem_key: &str,
    batch: &[PreparedUploadItem],
) -> Result<Receipts, EngineError> {
    if ctx.restart {
        return Ok([None, None]);
    }
    Ok(engine
        .storage()
        .get_app_metadata_pair(idem_key, legacy_key(ctx, batch).as_deref())
        .await?)
}

impl PlannedBatch {
    /// Never hold multiple batch locks. Another process can finish a send between
    /// preflight and our turn, so recheck its receipt after taking this batch's lock.
    pub(super) async fn lock_checked(
        &mut self,
        engine: &EngineHandle,
        ctx: &UploadBatchCtx<'_>,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        self._lock =
            acquire_upload_idem_lock(engine, &self.idem_key, ItemLockMode::Exclusive, cancel)
                .await?;
        let receipts = read_receipts(engine, ctx, &self.idem_key, &self.files).await?;
        if UploadIdemRecord::matching(receipts, &self.files, true)? != self.receipt {
            return Err(EngineError::execution_change(serde_json::json!({
                "field": "upload_receipt", "source_path": self.files[0].file.path.display().to_string()
            })));
        }
        if self.receipt.is_some() {
            verify_skipped_inputs(&self.files, cancel.clone()).await?;
        }
        Ok(())
    }
}

// Skips bypass the upload worker's per-part checks. Check the original
// source and sidecar bytes before accepting the receipt or journaling --rm.
pub(super) async fn verify_skipped_inputs(
    files: &[PreparedUploadItem],
    cancel: CancelToken,
) -> Result<(), EngineError> {
    let inputs: Vec<_> = files
        .iter()
        .flat_map(|item| std::iter::once(&item.file).chain(item.thumb.iter()))
        .map(|file| (file.canon_path.clone(), file.identity))
        .collect();
    tokio::task::spawn_blocking(move || {
        for (path, identity) in inputs {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            if let Some(meta) = super::remove::entry_metadata(&path)?
                && meta.is_file()
            {
                match identity.matches(&path, &meta, Some(&cancel)) {
                    Ok(true) => continue,
                    Ok(false) | Err(EngineError::Integrity(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            return Err(EngineError::execution_change(serde_json::json!({
                "field": "source_id", "source_path": path.display().to_string()
            })));
        }
        Ok(())
    })
    .await
    .map_err(|e| EngineError::Io(e.to_string()))?
}

impl PreparedUploadItem {
    // A member can block a duplicate send, never authorize a skip or removal.
    pub(super) fn member_id(&self) -> String {
        fingerprint((
            tdl_storage::encode_path(&self.file.canon_path),
            self.file.identity,
            self.kind.is_photo(),
            self.thumb_digest(),
        ))
    }

    pub(super) fn thumb_digest(&self) -> Option<[u8; 32]> {
        self.thumb.as_ref().and_then(|thumb| thumb.identity.sha256)
    }

    // Only execution needs per-part checks. A preview can reuse the hashes
    // computed while checking for a pending delivery.
    pub(super) fn fingerprint(
        &mut self,
        cancel: &CancelToken,
        part_size: Option<i32>,
        pin_parent: bool,
    ) -> Result<(), EngineError> {
        for file in std::iter::once(&mut self.file).chain(self.thumb.iter_mut()) {
            if pin_parent {
                let dir = super::remove::restore_parent(&file.canon_path)?;
                file.removal_parent = Some(OsIdentity::directory(&dir)?);
            }
            if file.identity.sha256.is_none() || part_size.is_some() {
                let part = part_size.map(|size| select_upload_part_size(size, file.identity.size));
                file.checks = file
                    .identity
                    .fingerprint(&file.canon_path, Some(cancel), part)?;
            }
        }
        Ok(())
    }
}

async fn inspect_batch(
    mut batch: Vec<PreparedUploadItem>,
    receipts: Receipts,
    ctx: &UploadBatchCtx<'_>,
    mode: BatchMode,
    part_size: i32,
    cancel: CancelToken,
) -> Result<(Vec<PreparedUploadItem>, Option<UploadIdemRecord>), EngineError> {
    let part_size = matches!(mode, BatchMode::Execute | BatchMode::Preflight).then_some(part_size);
    let pin_parent = ctx.remove && mode != BatchMode::Preview;
    let defer = mode.probing(ctx);
    tokio::task::spawn_blocking(move || {
        let inspected = batch
            .iter_mut()
            .try_for_each(|item| item.fingerprint(&cancel, part_size, pin_parent));
        // A concurrent cleanup can remove a later file after discovery.
        // Reserve the candidate intact. Only its locked execution may
        // decide to send, skip or remove it after checking the bytes.
        let fingerprinted = match inspected {
            Ok(()) => true,
            Err(e) if defer && !e.is_canceled() => false,
            Err(e) => return Err(e),
        };
        let receipt = UploadIdemRecord::matching(receipts, &batch, fingerprinted)?;
        Ok((batch, receipt))
    })
    .await
    .map_err(|e| EngineError::Io(format!("upload fingerprint task failed: {e}")))?
}

fn ambiguous_album(mode: BatchMode) -> EngineError {
    if mode == BatchMode::Preflight {
        return EngineError::PlanChanged {
            phase: "preflight",
            changes: serde_json::json!([{"field":"upload_receipt", "reason":"ambiguous_album"}]),
        };
    }
    EngineError::InvalidInput(
        "ambiguous album membership during pending cleanup. Check the destination and retry with the original inputs".into(),
    )
}

// Old receipts do not name their destination. Check the complete key before
// treating hard links as a conflict. Walk one ordered layout at a time so
// unrelated receipts never allocate the product of all possible aliases.
async fn album_layout(
    ctx: &UploadBatchCtx<'_>,
    key: &str,
    choices: &[&[usize]],
    items: &[&PreparedUploadItem],
    cancel: &CancelToken,
) -> Result<Option<(Vec<usize>, bool)>, EngineError> {
    if choices.iter().all(|names| names.len() == 1) {
        return Ok(Some((
            choices.iter().map(|names| names[0]).collect(),
            false,
        )));
    }
    // Upload discovery sorts the paths before forming an album. A single
    // input cannot occupy two slots, even if several members share an inode.
    let mut next = vec![0; choices.len()];
    let mut layout = Vec::<usize>::with_capacity(choices.len());
    loop {
        tokio::task::coop::consume_budget().await;
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let pos = layout.len();
        let Some(&i) = choices[pos].get(next[pos]) else {
            next[pos] = 0;
            if layout.pop().is_none() {
                return Ok(None);
            }
            continue;
        };
        next[pos] += 1;
        if layout
            .last()
            .is_some_and(|&prev| items[prev].file.path >= items[i].file.path)
        {
            continue;
        }
        layout.push(i);
        if layout.len() == choices.len() {
            let batch: Vec<_> = layout.iter().map(|&index| items[index].clone()).collect();
            if ctx.idem_key(&batch) == key || legacy_key(ctx, &batch).as_deref() == Some(key) {
                return Ok(Some((layout, true)));
            }
            layout.pop();
        }
    }
}

fn album_receipt(raw: &str, scope: &str) -> Option<UploadIdemRecord> {
    let record = serde_json::from_str::<UploadIdemRecord>(raw).ok()?;
    // v0.1.x recorded only message IDs. Such an album can limit an
    // uncertain retry, but cannot identify a file to skip or remove.
    let count = if record.source_identities.is_empty() {
        record.sent_message_ids.len()
    } else {
        record.source_identities.len()
    };
    if !(2..=MAX_GROUP_SIZE).contains(&count)
        || record.album_scope.as_deref().is_some_and(|s| s != scope)
    {
        return None;
    }
    Some(record)
}

impl UploadIdemRecord {
    // Older receipts have no member IDs. Try the original contiguous
    // layout, but require the entire old key to prove the paths and target.
    fn recover_member_ids(
        &self,
        ctx: &UploadBatchCtx<'_>,
        key: &str,
        items: &[&PreparedUploadItem],
        index: &HashMap<FileIdentity, Vec<usize>>,
    ) -> Option<Vec<String>> {
        let start = self
            .source_identities
            .iter()
            .enumerate()
            .find_map(|(pos, &id)| index.get(&metadata(id))?.first()?.checked_sub(pos))?;
        let mut batch = Vec::new();
        for (i, &id) in self.source_identities.iter().enumerate() {
            let mut item = (*items.get(start + i)?).clone();
            item.file.identity = id;
            if let Some(thumb) = &mut item.thumb {
                thumb.identity.sha256 = self.thumb_digests.get(i).copied().flatten();
            }
            batch.push(item);
        }
        if ctx.idem_key(&batch) != key && legacy_key(ctx, &batch).as_deref() != Some(key) {
            return None;
        }
        // Receipts predating content checks still bind both paths and their
        // metadata. Keep the stronger content check whenever a digest exists.
        Some(
            batch
                .iter()
                .map(|item| match item.file.identity.sha256 {
                    Some(_) => item.member_id(),
                    None => ctx.idem_key(std::slice::from_ref(item)),
                })
                .collect(),
        )
    }

    pub(super) async fn pending_start(
        &self,
        engine: &EngineHandle,
        ctx: &UploadBatchCtx<'_>,
        items: &[PreparedUploadItem],
        recorded: &[Vec<PreparedUploadItem>],
        first: &PreparedUploadItem,
    ) -> Result<PathBuf, EngineError> {
        let path = &first.file.path;
        if self.standalone {
            return Ok(path.clone());
        }
        let start = super::discover::pending_group_start(items, recorded, first);
        if ctx.group || start == *path {
            return Ok(start);
        }
        // Older sends can follow a grouped restart. A changed file invalidates
        // the album key but its unchanged siblings are still unsafe to resend.
        let fresh: HashSet<_> = items
            .iter()
            .rev()
            .take_while(|i| i.file.path >= start)
            .filter(|i| !i.cleanup_pending)
            .map(|i| metadata(i.file.identity))
            .collect();
        let prefix = format!("upload_idem:{}:", ctx.namespace.as_str());
        let scope = ctx.album_scope();
        let matches = engine
            .storage()
            .filter_app_metadata_prefix(&prefix, move |_, raw| {
                let members = album_receipt(&raw, &scope)?.source_identities;
                (members.is_empty() || members.into_iter().any(|id| fresh.contains(&metadata(id))))
                    .then_some(())
            })
            .await?;
        Ok(if matches.is_empty() {
            path.clone()
        } else {
            start
        })
    }
}

#[derive(Default)]
struct AlbumCandidates {
    layouts: BTreeSet<(Vec<usize>, bool)>,
    members: HashMap<FileIdentity, Arc<HashSet<String>>>,
}

// A new file can split a previous album in both current layouts. Discovery
// metadata identifies candidate groups without hashing all fresh inputs.
async fn album_candidates(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    items: &[&PreparedUploadItem],
    unreserved: usize,
    cancel: &CancelToken,
) -> Result<AlbumCandidates, EngineError> {
    let mut index: HashMap<_, Vec<usize>> = HashMap::new();
    for (i, item) in items.iter().enumerate() {
        index
            .entry(metadata(item.file.identity))
            .or_default()
            .push(i);
    }
    // An alias may name a reserved file as well as a fresh one. Expand only
    // receipts that could explain at least one still-unclaimed input.
    let fresh: HashSet<_> = items[..unreserved]
        .iter()
        .filter(|i| !i.cleanup_pending)
        .map(|i| metadata(i.file.identity))
        .collect();
    let prefix = format!("upload_idem:{}:", ctx.namespace.as_str());
    let scope = ctx.album_scope();
    let token = cancel.clone();
    let candidates = engine
        .storage()
        .filter_app_metadata_prefix(&prefix, move |key, raw| {
            if token.is_cancelled() {
                return None;
            }
            let record = album_receipt(&raw, &scope)?;
            record
                .source_identities
                .iter()
                .any(|&id| fresh.contains(&metadata(id)))
                .then_some((key, record))
        })
        .await?;
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let mut result = AlbumCandidates::default();
    for (key, record) in candidates {
        if let Some(choices) = record
            .source_identities
            .iter()
            .map(|&id| index.get(&metadata(id)).map(Vec::as_slice))
            .collect::<Option<Vec<_>>>()
            && let Some(layout) = album_layout(ctx, &key, &choices, items, cancel).await?
        {
            result.layouts.insert(layout);
        }
        let ids = match record.member_ids {
            Some(ids) if record.album_scope.is_some() => Some(ids),
            _ => record.recover_member_ids(ctx, &key, items, &index),
        };
        let Some(ids) = ids else {
            continue;
        };
        for (identity, id) in record.source_identities.into_iter().zip(ids) {
            let members = result.members.entry(metadata(identity)).or_default();
            Arc::make_mut(members).insert(id);
        }
    }
    Ok(result)
}

/// Only the normal receipt check can confirm the paths, destination, caption,
/// thumbnails and contents of an earlier album.
pub(super) async fn take_previous_albums(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    items: &mut Vec<PreparedUploadItem>,
    reserved: &[Vec<PreparedUploadItem>],
    cancel: &CancelToken,
) -> Result<Vec<Vec<PreparedUploadItem>>, EngineError> {
    let mut albums = Vec::new();
    if items.iter().all(|i| i.cleanup_pending) {
        return Ok(albums);
    }
    // A reserved member may be the only link to another album. Keep it in
    // the lookup, but never schedule a second batch that claims it.
    let all: Vec<_> = items
        .iter()
        .chain(reserved.iter().flatten())
        .chain(&ctx.delivery.skipped)
        .collect();
    let mut claimed: HashSet<_> = (items.len()..all.len()).collect();
    let candidates = album_candidates(engine, ctx, &all, items.len(), cancel).await?;
    for (indices, ambiguous) in candidates.layouts {
        if indices
            .iter()
            .all(|&i| i >= items.len() || all[i].cleanup_pending)
        {
            continue;
        }
        let batch = indices.iter().map(|&i| all[i].clone()).collect();
        let prior = plan_batch(engine, ctx, batch, BatchMode::Preview, cancel).await?;
        if prior.receipt.is_none() {
            continue;
        }
        if ambiguous || indices.into_iter().any(|i| !claimed.insert(i)) {
            return Err(ambiguous_album(ctx.mode));
        }
        albums.push(prior.files);
    }
    *items = std::mem::take(items)
        .into_iter()
        .enumerate()
        .filter_map(|(i, mut item)| {
            if claimed.contains(&i) {
                return None;
            }
            item.prior_members = candidates
                .members
                .get(&metadata(item.file.identity))
                .cloned();
            Some(item)
        })
        .collect();
    Ok(albums)
}

pub(super) async fn batch_receipts(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    batch: &[PreparedUploadItem],
    mode: BatchMode,
    cancel: &CancelToken,
) -> Result<(String, Option<ItemLock>, Receipts), EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    // General is an ordinary group post. Use the same batch lock,
    // transfer IDs and receipt regardless of how it was selected.
    let idem_key = ctx.idem_key(batch);
    // Regrouping only reserves candidates. Wait for a concurrent sender and
    // recheck its receipt when this batch actually reaches execution.
    let lock = if mode == BatchMode::Execute {
        acquire_upload_idem_lock(engine, &idem_key, ItemLockMode::Exclusive, cancel).await?
    } else {
        None
    };
    let receipts = read_receipts(engine, ctx, &idem_key, batch).await?;
    Ok((idem_key, lock, receipts))
}

pub(super) async fn plan_batch(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    mut batch: Vec<PreparedUploadItem>,
    mode: BatchMode,
    cancel: &CancelToken,
) -> Result<PlannedBatch, EngineError> {
    let (idem_key, lock, receipts) = batch_receipts(engine, ctx, &batch, mode, cancel).await?;
    // A concurrent sender rolls back a provisional receipt on definite
    // rejection. Only the same single can become fresh under its own lock.
    let absent = receipts.iter().all(Option::is_none);
    if mode == BatchMode::Execute
        && !ctx.group
        && absent
        && let [item] = batch.as_mut_slice()
        && !item.cleanup_pending
        && ctx.delivery.pending_batches.get(&item.file.path) == Some(&idem_key)
    {
        item.receipt_required = false;
    }
    // Regrouping probes candidate albums before execution. Only the actual
    // batch should stop an ordinary upload on a matching unresolved journal.
    let pending = &ctx.delivery.unresolved;
    let check_cleanup = mode == ctx.mode
        && batch
            .iter()
            .any(|i| i.prior_members.is_some() || pending.contains_key(&i.file.canon_path));
    let (batch, receipt) = if mode == BatchMode::Preview && !check_cleanup && absent {
        (batch, None)
    } else {
        inspect_batch(
            batch,
            receipts,
            ctx,
            mode,
            engine.config().app.part_size,
            cancel.clone(),
        )
        .await?
    };
    if check_cleanup
        && batch.iter().any(|i| {
            pending
                .get(&i.file.canon_path)
                .is_some_and(|records| records.iter().any(|r| r.matches_delivery(i)))
        })
    {
        return Err(EngineError::InvalidInput(
            "a previous upload was delivered but source cleanup is pending. Resolve the cleanup error or use --restart to resend".into()
        ));
    }
    if check_cleanup
        && receipt.is_none()
        && batch.iter().any(|i| {
            i.prior_members.as_ref().is_some_and(|ids| {
                ids.contains(&i.member_id()) || ids.contains(&ctx.idem_key(std::slice::from_ref(i)))
            })
        })
    {
        return Err(ambiguous_album(ctx.mode));
    }
    // An ordinary regrouping probe can reserve a pending batch intact.
    // Its actual turn rechecks delivery under the batch lock.
    if !mode.probing(ctx) && receipt.as_ref().is_some_and(|rec| !rec.completed) {
        return Err(incomplete_delivery());
    }
    Ok(PlannedBatch {
        files: batch,
        idem_key,
        receipt,
        _lock: lock,
    })
}

#[cfg(test)]
mod tests {
    use super::super::discover::{prepare_upload_item, test_files};
    use super::*;
    use tdl_protocol::PeerIdKind;

    fn prepare(file: std::path::PathBuf) -> [PreparedUploadItem; 1] {
        let file = test_files(&[file]).expect("collect").pop().expect("file");
        [prepare_upload_item(file, false, false).expect("prepare")]
    }

    #[test]
    fn general_receipt_fallback_respects_the_latest_attempt() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("input.bin");
        std::fs::write(&file, b"payload").expect("write");
        let batch = prepare(file);
        let complete = r#"{"completed":true,"sent_message_ids":[17]}"#;
        let pending = r#"{"completed":false,"sent_message_ids":[]}"#;
        let incomplete = r#"{"completed":true,"sent_message_ids":[]}"#;
        let mut restarted = UploadIdemRecord::decode(complete, &batch).expect("receipt");
        restarted.superseded_legacy = Some(fingerprint((pending, 3)));
        let shared = serde_json::to_string(&restarted).expect("serialize");
        for (current, old, updated, completed) in [
            (None, complete, 1, true),
            (None, pending, 1, false),
            (Some(pending), complete, 1, false),
            (Some(pending), complete, 2, false),
            (Some(pending), complete, 3, false),
            (Some(complete), complete, 1, true),
            (Some(complete), pending, 1, false),
            (Some(complete), pending, 2, false),
            (Some(complete), pending, 3, false),
            (Some(complete), incomplete, 3, false),
            (Some(&shared), pending, 3, true),
            (Some(&shared), pending, 4, false),
            (Some(&shared), incomplete, 3, false),
        ] {
            let receipts = [
                current.map(|r| (r.to_owned(), 2)),
                Some((old.to_owned(), updated)),
            ];
            for fingerprinted in [false, true] {
                let record = UploadIdemRecord::matching(receipts.clone(), &batch, fingerprinted)
                    .expect("valid receipt")
                    .expect("matching receipt");
                assert_eq!(record.completed, completed);
            }
        }
        for current in [None, Some((shared, 2))] {
            assert!(
                UploadIdemRecord::matching([current, Some(("{".into(), 3))], &batch, true).is_err()
            );
        }
        // A reservation can keep an unread candidate together, but its
        // receipt cannot authorize a skip when the actual bytes differ.
        let mut changed = batch.clone();
        changed[0].file.identity.sha256 = Some([1; 32]);
        restarted.source_identities = vec![changed[0].file.identity];
        restarted.thumb_digests = vec![None];
        let raw = serde_json::to_string(&restarted).expect("serialize");
        let receipts = [Some((raw, 2)), None];
        assert!(
            UploadIdemRecord::matching(receipts.clone(), &batch, false)
                .expect("reserve")
                .is_some()
        );
        changed[0].file.identity.sha256 = Some([2; 32]);
        assert!(
            UploadIdemRecord::matching(receipts, &changed, true)
                .expect("verify")
                .is_none()
        );
    }

    #[test]
    fn upload_idem_key_uses_canonical_thumb_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sub = tmp.path().join("sub");
        std::fs::create_dir_all(&sub).expect("mkdir sub");

        let direct_file = tmp.path().join("clip.bin");
        let thumb_file = tmp.path().join("clip.thumb");
        std::fs::write(&direct_file, b"payload").expect("write clip");
        // Minimal valid JPEG SOI + EOI magic bytes so MIME sniff accepts it as image/jpeg.
        std::fs::write(
            &thumb_file,
            [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9],
        )
        .expect("write thumb");

        let dotted_file = sub.join("..").join("clip.bin");
        let direct_items = prepare(direct_file);
        let dotted_items = prepare(dotted_file);

        let direct_thumb = direct_items[0].thumb.as_ref().expect("direct thumb");
        let dotted_thumb = dotted_items[0].thumb.as_ref().expect("dotted thumb");
        assert_ne!(direct_thumb.path, dotted_thumb.path);
        assert_eq!(direct_thumb.canon_path, dotted_thumb.canon_path);

        let ns = Namespace::default();
        let target = PeerRefData {
            kind: PeerIdKind::User,
            id: 42,
            access_hash: None,
        };
        let k1 = compute_upload_idem_key(&ns, &target, None, "cap", &direct_items);
        let k2 = compute_upload_idem_key(&ns, &target, None, "cap", &dotted_items);
        assert_eq!(k1, k2);
    }

    #[cfg(unix)]
    #[test]
    fn upload_idem_path_hash_distinguishes_non_utf8_bytes() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::path::PathBuf;

        let first = PathBuf::from(OsString::from_vec(b"/dir_\xff/clip.bin".to_vec()));
        let second = PathBuf::from(OsString::from_vec(b"/dir_\xfe/clip.bin".to_vec()));
        let mut first_hash = Sha256::new();
        hash_idem_path(&mut first_hash, &first);
        let mut second_hash = Sha256::new();
        hash_idem_path(&mut second_hash, &second);
        assert_ne!(first_hash.finalize(), second_hash.finalize());
    }
}
