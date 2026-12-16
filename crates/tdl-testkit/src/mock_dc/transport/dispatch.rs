use super::RpcDispatchOutcome;
use crate::crypto_server::{encode_rpc_error, encode_rpc_result};
use crate::mock_dc::faults::{GenericFaultAction, GenericFaultRule};
use crate::mock_dc::rpc_auth::try_dispatch_auth;
use crate::mock_dc::rpc_dialogs::{participant_bucket_for_filter, try_dispatch_dialogs};
use crate::mock_dc::rpc_media::try_dispatch_media;
use crate::mock_dc::rpc_send::try_dispatch_send;
use crate::mock_dc::state::{DcMetricsInner, MockAuditEntry, MockClusterShared, MockRequestRecord};
use flate2::read::GzDecoder;
use grammers_tl_types::{self as tl, Cursor, Deserializable, Identifiable, Serializable};
use std::borrow::Cow;
use std::io::Read;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

#[expect(
    clippy::too_many_arguments,
    reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
)]
pub(super) async fn dispatch_rpc(
    dc_id: i32,
    port: u16,
    is_media_only: bool,
    auth_key_id: i64,
    session_id: i64,
    req_msg_id: i64,
    raw_body: &[u8],
    conn_layer: &AtomicI32,
    shared: &MockClusterShared,
    metrics: &DcMetricsInner,
) -> RpcDispatchOutcome {
    let unwrapped = unwrap_wrappers(raw_body);
    if let Some(layer) = unwrapped.layer {
        conn_layer.store(layer, Ordering::Relaxed);
    }
    let effective_layer = unwrapped
        .layer
        .unwrap_or_else(|| conn_layer.load(Ordering::Relaxed));
    let mut cur = Cursor::from_slice(&unwrapped.body);
    let Ok(cid) = u32::deserialize(&mut cur) else {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
    };

    let rpc_name = rpc_name_for_constructor(cid);
    let takeout_id = unwrapped.takeout_id;

    {
        let mut audit = shared.audit_log.lock().await;
        let seq = shared.audit_seq.fetch_add(1, Ordering::Relaxed);
        audit.push(MockAuditEntry {
            seq,
            dc_id,
            port,
            is_media_only,
            auth_key_id,
            session_id,
            rpc_name: rpc_name.to_string(),
            takeout_id,
            layer: effective_layer,
            without_updates: unwrapped.without_updates,
        });
    }

    metrics.request_log.lock().await.push(MockRequestRecord {
        constructor_id: cid,
        takeout_id,
    });

    if let Some(tid) = takeout_id
        && !shared.active_takeouts.read().await.contains_key(&tid)
    {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "TAKEOUT_INVALID"));
    }

    let participant_bucket: Option<&'static str> =
        if cid == tl::functions::channels::GetParticipants::CONSTRUCTOR_ID {
            let mut peek_cur = Cursor::from_slice(&unwrapped.body[4..]);
            tl::functions::channels::GetParticipants::deserialize(&mut peek_cur)
                .ok()
                .map(|req| participant_bucket_for_filter(&req.filter))
        } else {
            None
        };

    let req_file_id: Option<i64> = if cid == tl::functions::upload::GetFile::CONSTRUCTOR_ID {
        let mut peek_cur = Cursor::from_slice(&unwrapped.body[4..]);
        tl::functions::upload::GetFile::deserialize(&mut peek_cur)
            .ok()
            .and_then(|req| match req.location {
                tl::enums::InputFileLocation::InputDocumentFileLocation(d) => Some(d.id),
                tl::enums::InputFileLocation::InputPhotoFileLocation(p) => Some(p.id),
                tl::enums::InputFileLocation::InputPeerPhotoFileLocation(pp) => Some(pp.photo_id),
                _ => None,
            })
    } else {
        None
    };

    if let Some(rule) = shared
        .faults
        .match_generic(rpc_name.as_ref(), dc_id, req_file_id, participant_bucket)
        .await
        && let Some(outcome) =
            apply_generic_fault_rule(rule, cid, req_msg_id, req_file_id, shared).await
    {
        return outcome;
    }

    if let Some(msg) = shared.faults.pop_constructor_flood_wait(cid).await {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 420, &msg));
    }

    if let Some(out) = try_dispatch_auth(
        cid,
        &mut cur,
        dc_id,
        auth_key_id,
        req_msg_id,
        takeout_id,
        shared,
    )
    .await
    {
        return out;
    }
    if let Some(out) = try_dispatch_dialogs(cid, &mut cur, auth_key_id, req_msg_id, shared).await {
        return out;
    }
    if let Some(out) = try_dispatch_send(cid, &rpc_name, &mut cur, req_msg_id, shared).await {
        return out;
    }
    if let Some(out) = try_dispatch_media(cid, &mut cur, dc_id, req_msg_id, shared, metrics).await {
        return out;
    }

    RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "UNSUPPORTED_MOCK_RPC"))
}

async fn apply_generic_fault_rule(
    rule: GenericFaultRule,
    cid: u32,
    req_msg_id: i64,
    req_file_id: Option<i64>,
    shared: &MockClusterShared,
) -> Option<RpcDispatchOutcome> {
    match rule.action {
        GenericFaultAction::Pass => None,
        GenericFaultAction::TcpReset => Some(RpcDispatchOutcome::DropTcp),
        GenericFaultAction::Stall => {
            if rule.stall_ms > 0 {
                tokio::time::sleep(Duration::from_millis(rule.stall_ms)).await;
            }
            None
        }
        GenericFaultAction::RpcError => {
            if rule.message == "FILE_REFERENCE_EXPIRED" {
                let mut meta_map = shared.per_file_meta.write().await;
                if let Some(fid) = rule.file_id.or(req_file_id) {
                    if let Some(meta) = meta_map.get_mut(&fid) {
                        meta.ref_expired = true;
                        meta.rejected_expired_once = true;
                    }
                } else {
                    for meta in meta_map.values_mut() {
                        meta.ref_expired = true;
                        meta.rejected_expired_once = true;
                    }
                }
            } else if let Some(target_dc) = rule
                .message
                .strip_prefix("FILE_MIGRATE_")
                .and_then(|s| s.parse::<i32>().ok())
                && let Some(fid) = rule.file_id.or(req_file_id)
            {
                if let Some(meta) = shared.per_file_meta.write().await.get_mut(&fid) {
                    meta.dc_id = Some(target_dc);
                }
                let mut faults = shared.faults.inner.lock().await;
                if faults.migrate_file_to_dc.contains_key(&fid) {
                    faults.migrate_file_to_dc.insert(fid, target_dc);
                }
            }
            Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                req_msg_id,
                rule.code,
                &rule.message,
            )))
        }
        GenericFaultAction::CdnReuploadNeeded => {
            if cid == tl::functions::upload::GetCdnFile::CONSTRUCTOR_ID {
                let res = tl::enums::upload::CdnFile::ReuploadNeeded(
                    tl::types::upload::CdnFileReuploadNeeded {
                        request_token: b"reup_req_tok".to_vec(),
                    },
                );
                Some(RpcDispatchOutcome::Reply(encode_rpc_result(
                    req_msg_id,
                    &res.to_bytes(),
                )))
            } else {
                None
            }
        }
    }
}

struct UnwrappedRpc {
    body: Vec<u8>,
    takeout_id: Option<i64>,
    layer: Option<i32>,
    without_updates: bool,
}

fn unwrap_wrappers(body: &[u8]) -> UnwrappedRpc {
    const MAX_WRAPPER_DEPTH: usize = 32;
    const MAX_UNPACKED_SIZE: u64 = 32 * 1024 * 1024;
    let mut current = body.to_vec();
    let mut takeout_id = None;
    let mut layer = None;
    let mut without_updates = false;

    for _ in 0..MAX_WRAPPER_DEPTH {
        if current.len() < 4 {
            break;
        }
        let cid = u32::from_le_bytes([current[0], current[1], current[2], current[3]]);
        let mut cur = Cursor::from_slice(&current[4..]);
        match cid {
            tl::functions::InvokeWithLayer::<Vec<u8>>::CONSTRUCTOR_ID => {
                if let Ok(l) = i32::deserialize(&mut cur) {
                    layer = Some(l);
                    current = current[4 + cur.pos()..].to_vec();
                    continue;
                }
                break;
            }
            tl::functions::InitConnection::<Vec<u8>>::CONSTRUCTOR_ID => {
                if let Some(rest) = skip_init_connection_fields(&current[4..]) {
                    current = rest;
                    continue;
                }
                break;
            }
            tl::functions::InvokeWithTakeout::<Vec<u8>>::CONSTRUCTOR_ID => {
                if let Ok(tid) = i64::deserialize(&mut cur) {
                    takeout_id = Some(tid);
                    current = current[4 + cur.pos()..].to_vec();
                    continue;
                }
                break;
            }
            tl::functions::InvokeWithoutUpdates::<Vec<u8>>::CONSTRUCTOR_ID => {
                without_updates = true;
                current = current[4..].to_vec();
                continue;
            }
            tl::functions::InvokeAfterMsg::<Vec<u8>>::CONSTRUCTOR_ID => {
                if i64::deserialize(&mut cur).is_ok() {
                    current = current[4 + cur.pos()..].to_vec();
                    continue;
                }
                break;
            }
            tl::functions::InvokeAfterMsgs::<Vec<u8>>::CONSTRUCTOR_ID => {
                if Vec::<i64>::deserialize(&mut cur).is_ok() {
                    current = current[4 + cur.pos()..].to_vec();
                    continue;
                }
                break;
            }
            0x3072_cfa1 => {
                if let Ok(packed) = Vec::<u8>::deserialize(&mut cur) {
                    let dec = GzDecoder::new(packed.as_slice());
                    let mut unpacked = Vec::new();
                    if dec
                        .take(MAX_UNPACKED_SIZE + 1)
                        .read_to_end(&mut unpacked)
                        .is_ok()
                        && (unpacked.len() as u64) <= MAX_UNPACKED_SIZE
                    {
                        current = unpacked;
                        continue;
                    }
                }
                break;
            }
            _ => break,
        }
    }

    UnwrappedRpc {
        body: current,
        takeout_id,
        layer,
        without_updates,
    }
}

fn skip_init_connection_fields(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut cur = Cursor::from_slice(bytes);
    let flags = u32::deserialize(&mut cur).ok()?;
    let _api_id = i32::deserialize(&mut cur).ok()?;
    let _device_model = String::deserialize(&mut cur).ok()?;
    let _system_version = String::deserialize(&mut cur).ok()?;
    let _app_version = String::deserialize(&mut cur).ok()?;
    let _system_lang_code = String::deserialize(&mut cur).ok()?;
    let _lang_pack = String::deserialize(&mut cur).ok()?;
    let _lang_code = String::deserialize(&mut cur).ok()?;
    if flags & 1 != 0 {
        let _proxy = tl::enums::InputClientProxy::deserialize(&mut cur).ok()?;
    }
    if flags & 2 != 0 {
        let _params = tl::enums::Jsonvalue::deserialize(&mut cur).ok()?;
    }
    Some(bytes[cur.pos()..].to_vec())
}

fn rpc_name_for_constructor(cid: u32) -> Cow<'static, str> {
    match cid {
        tl::functions::help::GetConfig::CONSTRUCTOR_ID => Cow::Borrowed("help.getConfig"),
        tl::functions::help::GetCdnConfig::CONSTRUCTOR_ID => Cow::Borrowed("help.getCdnConfig"),
        tl::functions::help::GetAppConfig::CONSTRUCTOR_ID => Cow::Borrowed("help.getAppConfig"),
        tl::functions::auth::LogOut::CONSTRUCTOR_ID => Cow::Borrowed("auth.logOut"),
        tl::functions::auth::SendCode::CONSTRUCTOR_ID => Cow::Borrowed("auth.sendCode"),
        tl::functions::auth::SignIn::CONSTRUCTOR_ID => Cow::Borrowed("auth.signIn"),
        tl::functions::account::GetPassword::CONSTRUCTOR_ID => Cow::Borrowed("account.getPassword"),
        tl::functions::auth::CheckPassword::CONSTRUCTOR_ID => Cow::Borrowed("auth.checkPassword"),
        tl::functions::auth::ExportLoginToken::CONSTRUCTOR_ID => {
            Cow::Borrowed("auth.exportLoginToken")
        }
        tl::functions::auth::ImportLoginToken::CONSTRUCTOR_ID => {
            Cow::Borrowed("auth.importLoginToken")
        }
        tl::functions::auth::ExportAuthorization::CONSTRUCTOR_ID => {
            Cow::Borrowed("auth.exportAuthorization")
        }
        tl::functions::auth::ImportAuthorization::CONSTRUCTOR_ID => {
            Cow::Borrowed("auth.importAuthorization")
        }
        tl::functions::account::InitTakeoutSession::CONSTRUCTOR_ID => {
            Cow::Borrowed("account.initTakeoutSession")
        }
        tl::functions::account::FinishTakeoutSession::CONSTRUCTOR_ID => {
            Cow::Borrowed("account.finishTakeoutSession")
        }
        tl::functions::contacts::ResolveUsername::CONSTRUCTOR_ID => {
            Cow::Borrowed("contacts.resolveUsername")
        }
        tl::functions::contacts::GetBlocked::CONSTRUCTOR_ID => Cow::Borrowed("contacts.getBlocked"),
        tl::functions::messages::GetDialogs::CONSTRUCTOR_ID => Cow::Borrowed("messages.getDialogs"),
        tl::functions::messages::GetForumTopics::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.getForumTopics")
        }
        tl::functions::messages::GetForumTopicsById::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.getForumTopicsByID")
        }
        tl::functions::channels::GetFullChannel::CONSTRUCTOR_ID => {
            Cow::Borrowed("channels.getFullChannel")
        }
        tl::functions::messages::GetFullChat::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.getFullChat")
        }
        tl::functions::channels::GetParticipants::CONSTRUCTOR_ID => {
            Cow::Borrowed("channels.getParticipants")
        }
        tl::functions::users::GetUsers::CONSTRUCTOR_ID => Cow::Borrowed("users.getUsers"),
        tl::functions::messages::GetChats::CONSTRUCTOR_ID => Cow::Borrowed("messages.getChats"),
        tl::functions::channels::GetChannels::CONSTRUCTOR_ID => {
            Cow::Borrowed("channels.getChannels")
        }
        tl::functions::messages::GetMessages::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.getMessages")
        }
        tl::functions::channels::GetMessages::CONSTRUCTOR_ID => {
            Cow::Borrowed("channels.getMessages")
        }
        tl::functions::messages::GetHistory::CONSTRUCTOR_ID => Cow::Borrowed("messages.getHistory"),
        tl::functions::messages::GetReplies::CONSTRUCTOR_ID => Cow::Borrowed("messages.getReplies"),
        tl::functions::messages::SendMessage::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.sendMessage")
        }
        tl::functions::messages::SendMedia::CONSTRUCTOR_ID => Cow::Borrowed("messages.sendMedia"),
        tl::functions::messages::UploadMedia::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.uploadMedia")
        }
        tl::functions::messages::SendMultiMedia::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.sendMultiMedia")
        }
        tl::functions::messages::ForwardMessages::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.forwardMessages")
        }
        tl::functions::upload::GetFile::CONSTRUCTOR_ID => Cow::Borrowed("upload.getFile"),
        tl::functions::upload::GetCdnFile::CONSTRUCTOR_ID => Cow::Borrowed("upload.getCdnFile"),
        tl::functions::upload::ReuploadCdnFile::CONSTRUCTOR_ID => {
            Cow::Borrowed("upload.reuploadCdnFile")
        }
        tl::functions::upload::GetCdnFileHashes::CONSTRUCTOR_ID => {
            Cow::Borrowed("upload.getCdnFileHashes")
        }
        tl::functions::upload::SaveFilePart::CONSTRUCTOR_ID => Cow::Borrowed("upload.saveFilePart"),
        tl::functions::upload::SaveBigFilePart::CONSTRUCTOR_ID => {
            Cow::Borrowed("upload.saveBigFilePart")
        }
        _ => Cow::Owned(format!("unknown_0x{cid:08x}")),
    }
}
