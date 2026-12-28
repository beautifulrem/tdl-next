use std::sync::atomic::{AtomicBool, Ordering};

use tdl_core::TransferKind;
use tdl_protocol::{ProtocolError, SendMediaRequest, UploadedFileDescriptor, encode_hex_lower};

use super::discover::{PreparedUploadItem, UploadFile, UploadKind, batch_name};
use super::{UploadBatchCtx, UploadIdemRecord, UploadedItemResult, delivered_items};
use crate::services::{deterministic_transfer_id, retry_rpc, verify_delivery};
use crate::{CancelToken, EngineError, EngineHandle, KernelUploadRequest};

// Both a main file and its sidecar are bound to the exact bytes and part size.
// Keep the seed format stable so interrupted uploads still resume.
async fn upload_single_file(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    seed: &str,
    file: &mut UploadFile,
    is_photo: bool,
    caption: &str,
    cancel: &CancelToken,
) -> Result<UploadedFileDescriptor, EngineError> {
    let digest = file
        .identity
        .sha256
        .ok_or_else(|| EngineError::Integrity("missing upload fingerprint".into()))?;
    let checks = file
        .checks
        .take()
        .ok_or_else(|| EngineError::Integrity("missing upload checks".into()))?;
    // The chunk size participates in the deterministic id so a different part layout never
    // collides with stale resume state, while an unchanged file keeps reusing it.
    let det_id = deterministic_transfer_id(
        format!("{seed}|{}|{}", encode_hex_lower(&digest), checks.part_size).as_bytes(),
    );
    let guard = engine.acquire_retry_key(format!("upload_retry:{det_id}"), det_id)?;
    let task_id = if ctx.restart {
        guard
            .prepare_restart(ctx.namespace, TransferKind::Upload, None)
            .await?;
        det_id
    } else if engine
        .storage()
        .get_task(det_id)
        .await?
        .is_some_and(|t| t.state.is_terminal())
    {
        guard
            .retry_id(ctx.namespace, TransferKind::Upload, |_| true)
            .await?
    } else {
        det_id
    };
    let req = KernelUploadRequest {
        task_id: Some(task_id),
        namespace: ctx.namespace.clone(),
        source_path: file.canon_path.clone(),
        upload_name: file.upload_name.clone(),
        mime_type: file.mime_type.to_owned(),
        is_photo,
        caption: caption.to_owned(),
        restart: ctx.restart,
        pause_on_cancel: true,
    };
    let res = engine
        .run_checked_upload(req, Some(checks), cancel.child_token())
        .await?;
    guard.completed(task_id).await;
    Ok(res.descriptor)
}

async fn upload_descriptors(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    idem_key: &str,
    batch: &mut [PreparedUploadItem],
    cancel: &CancelToken,
) -> Result<Vec<UploadedFileDescriptor>, EngineError> {
    let in_album = batch.len() > 1;
    let mut descriptors = Vec::with_capacity(batch.len());

    for (idx, item) in batch.iter_mut().enumerate() {
        let mut descriptor = upload_single_file(
            engine,
            ctx,
            &format!("{idem_key}|main|{idx}"),
            &mut item.file,
            item.kind.is_photo(),
            if idx == 0 { ctx.caption } else { "" },
            cancel,
        )
        .await?;
        if let Some(thumb) = &mut item.thumb {
            let uploaded = upload_single_file(
                engine,
                ctx,
                &format!("{idem_key}|thumb|{idx}"),
                thumb,
                false,
                "",
                cancel,
            )
            .await?;
            descriptor.thumb = Some(Box::new(uploaded));
        }

        if idx == 0 {
            descriptor.caption_entities = ctx.caption_entities.to_vec();
        }
        match &item.kind {
            UploadKind::Photo => {}
            UploadKind::Video(vm) => {
                descriptor.video_meta = Some(*vm);
            }
            UploadKind::Audio(meta) => {
                descriptor.audio_meta = Some(meta.clone());
            }
            UploadKind::Document => {
                descriptor.force_file = in_album;
            }
        }
        descriptors.push(descriptor);
    }
    Ok(descriptors)
}

// Only a definitive server rejection lets us restore the old receipt. A
// disconnected or canceled send may have reached its destination.
fn delivery_rejected(err: &ProtocolError) -> bool {
    matches!(
        err,
        ProtocolError::PermissionDenied(_)
            | ProtocolError::AuthKeyDuplicated
            | ProtocolError::AuthKeyUnregistered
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
            | ProtocolError::DropAuthorForbidden
    )
}

pub(super) async fn upload_and_send_batch(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    idem_key: &str,
    batch: &mut [PreparedUploadItem],
    uploaded: &mut Vec<UploadedItemResult>,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    let descriptors = upload_descriptors(engine, ctx, idem_key, batch, cancel).await?;
    let in_album = batch.len() > 1;
    let send_req = SendMediaRequest {
        target: ctx.target_peer.clone(),
        reply_to_topic_id: ctx.topic_id,
        silent: false,
        items: descriptors,
    };
    // Preparing the hosted media cannot deliver an album. A failure or
    // interruption here is safe to retry without a pending delivery record.
    let album = if in_album {
        retry_rpc(engine, Some(ctx.target_peer), cancel, || {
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
        .save_app_metadata(idem_key, &pending, tdl_core::now_unix_ms())
        .await?;

    let uncertain = AtomicBool::new(false);
    let send = retry_rpc(engine, Some(ctx.target_peer), cancel, || async {
        uncertain.store(true, Ordering::Relaxed);
        let result = match &album {
            Some(req) => engine.backend().send_existing_media(req.clone()).await,
            None => engine.backend().send_media(send_req.clone()).await,
        };
        if result.as_ref().is_err_and(delivery_rejected) {
            uncertain.store(false, Ordering::Relaxed);
        }
        result
    })
    .await;
    let sent_ids = match send {
        Ok(ids) => ids,
        Err(err) if !uncertain.load(Ordering::Relaxed) => {
            if let Err(rollback) =
                settle_receipt(engine, idem_key, &pending, previous.as_deref()).await
            {
                return Err(EngineError::Storage(format!(
                    "{err}. Could not roll back the receipt for the upload of {} ({rollback}). Check the destination before using --restart",
                    batch_name(batch)
                )));
            }
            return Err(err);
        }
        Err(EngineError::Canceled) => return Err(EngineError::Canceled),
        Err(err) => {
            return Err(EngineError::InvalidResponse(format!(
                "delivery of {} uncertain ({err}). Check the destination before using --restart",
                batch_name(batch)
            )));
        }
    };
    let delivery = verify_delivery(&sent_ids, batch.len());
    if delivery.is_ok() {
        // Saving the receipt can still fail.
        uploaded.extend(delivered_items(ctx, batch, &sent_ids));
    }
    record.completed = delivery.is_ok();
    record.sent_message_ids = sent_ids;
    let rec_json = serde_json::to_string(&record).map_err(|e| EngineError::Io(e.to_string()))?;
    settle_receipt(engine, idem_key, &pending, Some(&rec_json))
        .await
        .map_err(|err| EngineError::Storage(format!(
            "could not save the delivery receipt of {} ({err}). Check the destination before using --restart",
            batch_name(batch)
        )))?;

    delivery.map_err(|_| {
        EngineError::InvalidResponse(format!(
            "incomplete delivery confirmation for {}; check the destination before using --restart",
            batch_name(batch)
        ))
    })
}

async fn settle_receipt(
    engine: &EngineHandle,
    key: &str,
    pending: &str,
    replacement: Option<&str>,
) -> Result<(), EngineError> {
    let storage = engine.storage();
    let changed = match replacement {
        Some(value) => {
            storage
                .replace_app_metadata_if(key, pending, value, tdl_core::now_unix_ms())
                .await?
        }
        None => storage.delete_app_metadata_if(key, pending).await?,
    };
    if !changed {
        return Err(EngineError::Storage(
            "pending upload receipt changed or was not written".into(),
        ));
    }
    Ok(())
}
