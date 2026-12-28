use std::sync::atomic::Ordering;

use aes::cipher::{KeyIvInit, StreamCipher};
use grammers_tl_types::{self as tl, Cursor, Identifiable, Serializable};

use tdl_protocol::FileHashEntry;

use crate::crypto_server::{encode_rpc_error, encode_rpc_result, sha256_bytes};

use super::faults::format_flood_wait_message;
use super::state::{DcMetricsInner, GetFileRecord, MockClusterShared};
use super::transport::RpcDispatchOutcome;

type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;

pub(super) async fn try_dispatch_media(
    cid: u32,
    cur: &mut Cursor<'_>,
    dc_id: i32,
    req_msg_id: i64,
    shared: &MockClusterShared,
    metrics: &DcMetricsInner,
) -> Option<RpcDispatchOutcome> {
    let out = match cid {
        tl::functions::upload::GetFile::CONSTRUCTOR_ID => {
            let req = decode_tl!(tl::functions::upload::GetFile, cur, req_msg_id);
            metrics.get_file_offsets.lock().await.push(req.offset);
            handle_get_file(dc_id, req_msg_id, req, shared, metrics).await
        }
        tl::functions::upload::GetCdnFile::CONSTRUCTOR_ID => {
            let req = decode_tl!(tl::functions::upload::GetCdnFile, cur, req_msg_id);
            RpcDispatchOutcome::Reply(handle_get_cdn_file(req_msg_id, req, shared).await)
        }
        tl::functions::upload::ReuploadCdnFile::CONSTRUCTOR_ID => {
            let req = decode_tl!(tl::functions::upload::ReuploadCdnFile, cur, req_msg_id);
            shared
                .faults
                .update(|f| {
                    f.require_reupload_once = false;
                })
                .await;
            let hashes = resolve_cdn_hashes(&req.file_token, None, shared).await;
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &hashes.to_bytes()))
        }
        tl::functions::upload::GetCdnFileHashes::CONSTRUCTOR_ID => {
            let req = decode_tl!(tl::functions::upload::GetCdnFileHashes, cur, req_msg_id);
            metrics
                .get_cdn_file_hashes_offsets
                .lock()
                .await
                .push(req.offset);
            let hashes = resolve_cdn_hashes(&req.file_token, Some(req.offset), shared).await;
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &hashes.to_bytes()))
        }
        tl::functions::upload::SaveFilePart::CONSTRUCTOR_ID => {
            let req = decode_tl!(tl::functions::upload::SaveFilePart, cur, req_msg_id);
            handle_save_upload_part(
                req_msg_id,
                req.file_id,
                req.file_part,
                req.bytes,
                false,
                shared,
                metrics,
            )
            .await
        }
        tl::functions::upload::SaveBigFilePart::CONSTRUCTOR_ID => {
            let req = decode_tl!(tl::functions::upload::SaveBigFilePart, cur, req_msg_id);
            handle_save_upload_part(
                req_msg_id,
                req.file_id,
                req.file_part,
                req.bytes,
                true,
                shared,
                metrics,
            )
            .await
        }
        _ => return None,
    };
    Some(out)
}

struct InFlightUploadGuard<'a>(&'a DcMetricsInner);

impl<'a> InFlightUploadGuard<'a> {
    fn new(metrics: &'a DcMetricsInner) -> Self {
        let in_flight = metrics.in_flight_uploads.fetch_add(1, Ordering::AcqRel) + 1;
        metrics
            .max_concurrent_uploads
            .fetch_max(in_flight, Ordering::AcqRel);
        Self(metrics)
    }
}

impl Drop for InFlightUploadGuard<'_> {
    fn drop(&mut self) {
        self.0.in_flight_uploads.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn handle_save_upload_part(
    req_msg_id: i64,
    file_id: i64,
    file_part: i32,
    bytes: Vec<u8>,
    is_big: bool,
    shared: &MockClusterShared,
    metrics: &DcMetricsInner,
) -> RpcDispatchOutcome {
    let should_drop = {
        let mut faults = shared.faults.inner.lock().await;
        if let Some(ref mut rem) = faults.drop_tcp_after_save_part_requests {
            if *rem == 0 {
                faults.drop_tcp_after_save_part_requests = None;
                true
            } else {
                *rem -= 1;
                false
            }
        } else {
            false
        }
    };
    if should_drop {
        return RpcDispatchOutcome::DropTcp;
    }
    let _in_flight_guard = InFlightUploadGuard::new(metrics);
    if let Some(delay) = shared.faults.snapshot().await.upload_delay {
        tokio::time::sleep(delay).await;
    }
    shared
        .uploaded_parts
        .lock()
        .await
        .entry(file_id)
        .or_default()
        .insert(file_part, bytes);
    if is_big {
        shared.uploaded_big_flags.lock().await.insert(file_id, true);
    }
    drop(_in_flight_guard);
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &true.to_bytes()))
}

async fn resolve_cdn_hashes(
    file_token: &[u8],
    min_offset: Option<i64>,
    shared: &MockClusterShared,
) -> Vec<tl::enums::FileHash> {
    let faults = shared.faults.snapshot().await;
    if faults.omit_cdn_hashes
        || min_offset.is_some_and(|req_off| {
            faults
                .omit_cdn_hashes_from_offset
                .is_some_and(|o| req_off >= o)
        })
    {
        return Vec::new();
    }
    if let Some(custom_entries) = faults.custom_cdn_hashes {
        return custom_entries
            .into_iter()
            .filter(|h| min_offset.is_none_or(|off| (h.offset as i64) >= off))
            .map(entry_to_tl_hash)
            .collect();
    }
    let mut all = build_cdn_hashes_for_token(file_token, shared).await;
    if let Some(off) = min_offset {
        all.retain(|tl::enums::FileHash::Hash(h)| h.offset >= off);
    }
    if let Some(cap) = faults.partial_cdn_hashes_max_blocks {
        all.truncate(cap);
    }
    all
}

async fn handle_get_peer_photo(
    req_msg_id: i64,
    photo_id: i64,
    offset: i64,
    limit: i32,
    shared: &MockClusterShared,
    metrics: &DcMetricsInner,
) -> RpcDispatchOutcome {
    let expired = {
        let mut faults = shared.faults.inner.lock().await;
        if let Some((secs, premium)) = faults.next_flood_wait.take() {
            let msg = format_flood_wait_message(secs, premium);
            return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 420, &msg));
        }
        faults.expired_peer_photos.contains(&photo_id)
    };
    if expired {
        return RpcDispatchOutcome::Reply(encode_rpc_error(
            req_msg_id,
            400,
            "FILE_REFERENCE_EXPIRED",
        ));
    }
    let photos = shared.peer_photos.read().await;
    let Some(data) = photos.get(&photo_id) else {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 404, "LOCATION_INVALID"));
    };
    let bytes = slice_bytes(data, offset, limit);
    let served_len = bytes.len();
    metrics
        .get_file_bytes_served
        .fetch_add(served_len as u64, Ordering::Relaxed);
    metrics.get_file_records.lock().await.push(GetFileRecord {
        offset,
        limit,
        served_len,
    });
    let res = tl::enums::upload::File::File(tl::types::upload::File {
        r#type: tl::enums::storage::FileType::FileJpeg,
        mtime: 1_700_000_000,
        bytes,
    });
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
}

struct CdnRedirectPlan {
    omit_hashes: bool,
    custom_hashes: Option<Vec<FileHashEntry>>,
    max_blocks: Option<usize>,
}

async fn try_build_cdn_redirect(
    req_msg_id: i64,
    file_id: i64,
    offset: i64,
    meta_corrupt_hash: bool,
    plan: CdnRedirectPlan,
    shared: &MockClusterShared,
) -> Option<RpcDispatchOutcome> {
    let (token_key, mock) = {
        let tokens = shared.cdn_tokens.read().await;
        tokens
            .iter()
            .find(|(_, m)| m.file_id == file_id)
            .map(|(k, m)| (k.clone(), m.clone()))?
    };
    let hashes = if plan.omit_hashes {
        Vec::new()
    } else if let Some(custom) = plan.custom_hashes {
        custom
    } else {
        let mut all = compute_file_hashes(
            shared
                .files
                .read()
                .await
                .get(&file_id)
                .map(Vec::as_slice)
                .unwrap_or_default(),
        );
        if mock.corrupt_hash || meta_corrupt_hash {
            for h in &mut all {
                h.hash[0] ^= 0xff;
            }
        }
        if let Some(cap) = plan.max_blocks {
            let start_block = (offset.max(0) as u64 / 131_072) * 131_072;
            all.retain(|h| h.offset >= start_block);
            all.truncate(cap);
        }
        all
    };
    let redirect = tl::enums::upload::File::CdnRedirect(tl::types::upload::FileCdnRedirect {
        dc_id: 203,
        file_token: token_key,
        encryption_key: mock.encryption_key.to_vec(),
        encryption_iv: mock.encryption_iv.to_vec(),
        file_hashes: hashes.into_iter().map(entry_to_tl_hash).collect(),
    });
    Some(RpcDispatchOutcome::Reply(encode_rpc_result(
        req_msg_id,
        &redirect.to_bytes(),
    )))
}

async fn handle_get_file(
    dc_id: i32,
    req_msg_id: i64,
    req: tl::functions::upload::GetFile,
    shared: &MockClusterShared,
    metrics: &DcMetricsInner,
) -> RpcDispatchOutcome {
    {
        let mut faults = shared.faults.inner.lock().await;
        if let Some(ref mut rem) = faults.drop_tcp_after_get_file_requests {
            if *rem == 0 {
                faults.drop_tcp_after_get_file_requests = None;
                return RpcDispatchOutcome::DropTcp;
            }
            *rem -= 1;
        }
        if let Some(stall) = faults.stall_next_get_file.take() {
            drop(faults);
            tokio::time::sleep(stall).await;
        }
    }

    if let tl::enums::InputFileLocation::InputPeerPhotoFileLocation(pp) = &req.location {
        return handle_get_peer_photo(
            req_msg_id,
            pp.photo_id,
            req.offset,
            req.limit,
            shared,
            metrics,
        )
        .await;
    }

    let (file_id, file_ref) = match &req.location {
        tl::enums::InputFileLocation::InputDocumentFileLocation(d) => {
            (d.id, d.file_reference.as_slice())
        }
        tl::enums::InputFileLocation::InputPhotoFileLocation(p) => {
            (p.id, p.file_reference.as_slice())
        }
        _ => {
            return RpcDispatchOutcome::Reply(encode_rpc_error(
                req_msg_id,
                400,
                "LOCATION_INVALID",
            ));
        }
    };

    let file_meta = shared.per_file_meta.read().await.get(&file_id).cloned();

    let (cdn_plan, delay) = {
        let mut faults = shared.faults.inner.lock().await;
        if let Some((secs, premium)) = faults.next_flood_wait.take() {
            let msg = format_flood_wait_message(secs, premium);
            return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 420, &msg));
        }
        let per_file_expired = file_meta.as_ref().is_some_and(|m| {
            m.ref_expired
                || (!file_ref.is_empty()
                    && m.file_ref.as_deref().is_some_and(|exp| exp != file_ref))
        });
        if faults.expired_file_refs.contains(file_ref) || per_file_expired {
            drop(faults);
            if let Some(meta) = shared.per_file_meta.write().await.get_mut(&file_id) {
                meta.rejected_expired_once = true;
            }
            return RpcDispatchOutcome::Reply(encode_rpc_error(
                req_msg_id,
                400,
                "FILE_REFERENCE_EXPIRED",
            ));
        }
        let target_migrate = faults
            .migrate_file_to_dc
            .get(&file_id)
            .copied()
            .or_else(|| file_meta.as_ref().and_then(|m| m.dc_id));
        if let Some(target_dc) = target_migrate
            && dc_id != target_dc
        {
            let err_msg = format!("FILE_MIGRATE_{target_dc}");
            faults
                .triggered_history
                .push(format!("upload.getFile@{dc_id}:rpc_error:{err_msg}"));
            drop(faults);
            if let Some(meta) = shared.per_file_meta.write().await.get_mut(&file_id) {
                meta.dc_id = Some(target_dc);
            }
            return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 303, &err_msg));
        }
        let cdn_enabled = faults.cdn_redirect_files.contains(&file_id)
            || file_meta.as_ref().is_some_and(|m| m.cdn_enabled);
        let cdn_plan = (req.cdn_supported && cdn_enabled).then(|| CdnRedirectPlan {
            omit_hashes: faults.omit_cdn_hashes,
            custom_hashes: faults.custom_cdn_hashes.clone(),
            max_blocks: faults.partial_cdn_hashes_max_blocks,
        });
        (cdn_plan, faults.chunk_delay)
    };

    if let Some(plan) = cdn_plan
        && let Some(redirect) = try_build_cdn_redirect(
            req_msg_id,
            file_id,
            req.offset,
            file_meta.as_ref().is_some_and(|m| m.cdn_corrupt_hash),
            plan,
            shared,
        )
        .await
    {
        return redirect;
    }

    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }

    let files = shared.files.read().await;
    let Some(data) = files.get(&file_id) else {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 404, "LOCATION_INVALID"));
    };
    let slice = slice_bytes(data, req.offset, req.limit);
    let served_len = slice.len();
    metrics
        .get_file_bytes_served
        .fetch_add(served_len as u64, Ordering::Relaxed);
    metrics.get_file_records.lock().await.push(GetFileRecord {
        offset: req.offset,
        limit: req.limit,
        served_len,
    });

    let res = tl::enums::upload::File::File(tl::types::upload::File {
        r#type: tl::enums::storage::FileType::FilePartial,
        mtime: 1_700_000_000,
        bytes: slice,
    });
    RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
}

async fn handle_get_cdn_file(
    req_msg_id: i64,
    req: tl::functions::upload::GetCdnFile,
    shared: &MockClusterShared,
) -> Vec<u8> {
    let tokens = shared.cdn_tokens.read().await;
    let Some(mock) = tokens.get(&req.file_token).cloned() else {
        return encode_rpc_error(req_msg_id, 400, "FILE_TOKEN_INVALID");
    };
    drop(tokens);

    let (stall_cdn, reupload_once, tamper_rel_offset, truncate_len) = {
        let mut faults = shared.faults.inner.lock().await;
        let stall_cdn = faults.stall_next_cdn_get_file.take();
        let tamper_rel = faults
            .tamper_cdn_offsets
            .iter()
            .copied()
            .find(|&o| o >= req.offset && o < req.offset + i64::from(req.limit))
            .map(|o| (o - req.offset) as usize);
        let truncate_len = faults.truncate_cdn_offsets.get(&req.offset).copied();
        (
            stall_cdn,
            faults.require_reupload_once,
            tamper_rel,
            truncate_len,
        )
    };
    if let Some(stall) = stall_cdn {
        tokio::time::sleep(stall).await;
    }
    if reupload_once {
        let res =
            tl::enums::upload::CdnFile::ReuploadNeeded(tl::types::upload::CdnFileReuploadNeeded {
                request_token: b"reup_req_tok".to_vec(),
            });
        return encode_rpc_result(req_msg_id, &res.to_bytes());
    }

    let files = shared.files.read().await;
    let Some(data) = files.get(&mock.file_id) else {
        return encode_rpc_error(req_msg_id, 404, "LOCATION_INVALID");
    };
    let start = req.offset.max(0) as usize;
    let mut chunk = slice_bytes(data, req.offset, req.limit);
    if let Some(max_len) = truncate_len {
        chunk.truncate(max_len);
    }

    let block_index = (start as u64 / 16) as u32;
    let mut iv = mock.encryption_iv;
    iv[12..16].copy_from_slice(&block_index.to_be_bytes());
    let mut cipher = Aes256Ctr::new(&mock.encryption_key.into(), &iv.into());
    cipher.apply_keystream(&mut chunk);

    if let Some(rel) = tamper_rel_offset
        && rel < chunk.len()
    {
        chunk[rel] ^= 0xff;
    }

    let res = tl::enums::upload::CdnFile::File(tl::types::upload::CdnFile { bytes: chunk });
    encode_rpc_result(req_msg_id, &res.to_bytes())
}

async fn build_cdn_hashes_for_token(
    token: &[u8],
    shared: &MockClusterShared,
) -> Vec<tl::enums::FileHash> {
    let tokens = shared.cdn_tokens.read().await;
    let Some(mock) = tokens.get(token).cloned() else {
        return Vec::new();
    };
    drop(tokens);
    let files = shared.files.read().await;
    let Some(data) = files.get(&mock.file_id) else {
        return Vec::new();
    };
    let meta_corrupt = shared
        .per_file_meta
        .read()
        .await
        .get(&mock.file_id)
        .is_some_and(|m| m.cdn_corrupt_hash);
    let corrupt = mock.corrupt_hash || meta_corrupt;
    compute_file_hashes(data)
        .into_iter()
        .map(|mut h| {
            if corrupt {
                h.hash[0] ^= 0xff;
            }
            entry_to_tl_hash(h)
        })
        .collect()
}

fn entry_to_tl_hash(h: FileHashEntry) -> tl::enums::FileHash {
    tl::enums::FileHash::Hash(tl::types::FileHash {
        offset: h.offset as i64,
        limit: h.limit,
        hash: h.hash.to_vec(),
    })
}

fn slice_bytes(data: &[u8], offset: i64, limit: i32) -> Vec<u8> {
    let start = offset.max(0) as usize;
    if start >= data.len() {
        Vec::new()
    } else {
        let end = (start + limit.max(0) as usize).min(data.len());
        data[start..end].to_vec()
    }
}

fn compute_file_hashes(data: &[u8]) -> Vec<FileHashEntry> {
    const HASH_BLOCK: usize = 131_072;
    let mut out = Vec::new();
    for (idx, chunk) in data.chunks(HASH_BLOCK).enumerate() {
        let offset = (idx * HASH_BLOCK) as u64;
        let hash = sha256_bytes(&[chunk]);
        out.push(FileHashEntry {
            offset,
            limit: chunk.len() as i32,
            hash,
        });
    }
    out
}

pub(super) async fn refresh_expired_file_refs(shared: &MockClusterShared) {
    let mut meta_map = shared.per_file_meta.write().await;
    for meta in meta_map.values_mut() {
        if meta.ref_expired && meta.rejected_expired_once {
            meta.ref_expired = false;
            meta.rejected_expired_once = false;
            if let Some(refreshed) = meta.refreshed_ref.clone() {
                meta.file_ref = Some(refreshed);
            }
        }
    }
}
