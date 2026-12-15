use super::{
    PreparedUploadItem, UploadBatchCtx, UploadIdemRecord, UploadKind, now_unix_ms,
    upload_single_file,
};
use crate::services::{retry_on_flood_and_slowmode, verify_delivery};
use crate::{CancelToken, EngineError, EngineHandle, KernelUploadRequest};
use std::sync::atomic::{AtomicBool, Ordering};
use tdl_protocol::{ProtocolError, SendMediaRequest, UploadedFileDescriptor, encode_hex_lower};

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
    Ok(descriptors)
}

pub(super) async fn upload_and_send_batch(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    idem_key: &str,
    batch: &mut [PreparedUploadItem],
    cancel: &CancelToken,
) -> Result<Vec<i32>, EngineError> {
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
            restore_receipt(engine, idem_key, previous, &pending).await?;
            return Err(err);
        }
        Err(EngineError::Canceled) => return Err(EngineError::Canceled),
        Err(err) => {
            return Err(EngineError::InvalidResponse(format!(
                "delivery uncertain ({err}). Check the destination before using --restart"
            )));
        }
    };
    let delivery = verify_delivery(&sent_ids, batch.len());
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

async fn restore_receipt(
    engine: &EngineHandle,
    idem_key: &str,
    previous: Option<String>,
    pending: &str,
) -> Result<(), EngineError> {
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
            .delete_app_metadata_if(idem_key, pending)
            .await?;
    }
    Ok(())
}
