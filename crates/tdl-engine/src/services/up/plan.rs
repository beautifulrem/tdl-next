//! Upload identity, receipt compatibility and per-batch lock lifetime.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tdl_core::Namespace;
use tdl_protocol::{PeerRefData, encode_hex_lower};

use super::{PreparedUploadItem, UploadBatchCtx};
use crate::scheduler::select_upload_part_size;
use crate::services::file_identity::FileIdentity;
use crate::services::{peer_kind_tag, verify_delivery};
use crate::transfer_lock::{ItemLock, acquire_item_lock, transfer_lock_path};
use crate::{CancelToken, EngineError, EngineHandle};

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct UploadIdemRecord {
    pub(super) completed: bool,
    pub(super) sent_message_ids: Vec<i32>,
    #[serde(default)]
    pub(super) source_identities: Vec<FileIdentity>,
    #[serde(default)]
    pub(super) thumb_digests: Vec<Option<[u8; 32]>>,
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
            && self.thumb_digests.iter().copied().eq(batch
                .iter()
                .map(|i| i.thumb.as_ref().and_then(|t| t.identity.sha256)))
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

pub(super) struct PlannedBatch {
    pub(super) files: Vec<PreparedUploadItem>,
    pub(super) idem_key: String,
    pub(super) receipt: Option<UploadIdemRecord>,
    // Keep the lock until both the receipt and any removals are settled.
    _lock: Option<ItemLock>,
}

pub(super) async fn plan_batch(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    batch: Vec<PreparedUploadItem>,
    verifying: bool,
    cancel: &CancelToken,
) -> Result<PlannedBatch, EngineError> {
    // General is an ordinary group post. Use the same batch lock,
    // transfer IDs and receipt regardless of how it was selected.
    let key_for = |topic| {
        compute_upload_idem_key(
            ctx.namespace,
            ctx.target_peer,
            topic,
            ctx.raw_caption,
            &batch,
        )
    };
    let effective_topic = ctx.topic_id.filter(|&id| id > 1);
    let idem_key = key_for(effective_topic);
    let lock = if verifying {
        acquire_upload_idem_lock(engine, &idem_key, cancel).await?
    } else {
        None
    };
    let mut receipts = [None, None];
    if !ctx.restart {
        receipts[0] = engine.storage().get_app_metadata(&idem_key).await?;
        if effective_topic.is_none() {
            // Older versions stored explicit --topic 1 under its own key.
            receipts[1] = engine.storage().get_app_metadata(&key_for(Some(1))).await?;
        }
    }
    let pending = ctx.pending;
    // Hash sources once per batch so idempotent skips, post-send removals, and wire
    // payloads all bind the inspected bytes, not just metadata. Real runs also record
    // per-part digests in the same pass; fresh previews stay hash-free.
    let configured = engine.config().app.part_size;

    let has_pending = !ctx.restart
        && !pending.is_empty()
        && batch
            .iter()
            .any(|item| pending.contains_key(&item.file.canon_path));
    let batch =
        if verifying || ctx.fingerprint || receipts.iter().any(Option::is_some) || has_pending {
            let cancel = cancel.clone();
            tokio::task::spawn_blocking(move || {
                let mut batch = batch;
                let part_size =
                    |size: u64| verifying.then(|| select_upload_part_size(configured, size));
                for item in &mut batch {
                    for file in std::iter::once(&mut item.file).chain(item.thumb.iter_mut()) {
                        let reviewed = file.identity.sha256;
                        file.checks = file.identity.fingerprint(
                            &file.canon_path,
                            Some(&cancel),
                            part_size(file.identity.size),
                        )?;
                        if reviewed.is_some() && reviewed != file.identity.sha256 {
                            return Err(EngineError::execution_change(json!({
                                "field": "content",
                                "source_path": file.path.display().to_string()
                            })));
                        }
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
    let receipt = UploadIdemRecord::matching(receipts, &batch)?;
    if let Some(rec) = &receipt
        && (!rec.completed || verify_delivery(&rec.sent_message_ids, batch.len()).is_err())
    {
        return Err(EngineError::InvalidResponse(
                    "previous upload has incomplete delivery confirmation; check the destination before using --restart".into(),
                ));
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
    use super::super::discover::{collect_upload_files, prepare_upload_item};
    use super::*;
    use crate::services::ExtensionFilter;
    use tdl_protocol::PeerIdKind;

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
        let prepare = |file| {
            let file = collect_upload_files(&[file], &ExtensionFilter::All)
                .expect("collect")
                .pop()
                .expect("file");
            [prepare_upload_item(file, false).expect("prepare")]
        };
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
