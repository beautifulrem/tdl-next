use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use grammers_tl_types::{self as tl, Identifiable};
use serde_json::{Value, json};

use crate::mock_dc::{MockClusterStateSnapshot, MockSentRecord};

pub(super) fn snapshot_to_json(snap: MockClusterStateSnapshot) -> Value {
    let mut sent_records = Vec::new();
    let mut forwarded_messages = Vec::new();
    for rec in snap.sent_records {
        if rec.constructor_id == tl::functions::messages::ForwardMessages::CONSTRUCTOR_ID {
            forwarded_messages.push(forward_record_to_json(&rec));
        } else {
            sent_records.push(sent_record_to_json(&rec));
        }
    }

    let mut uploaded_parts: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (fid, parts) in snap.uploaded_parts {
        let mut inner = BTreeMap::new();
        for (pidx, bytes) in parts {
            inner.insert(pidx.to_string(), STANDARD.encode(bytes));
        }
        uploaded_parts.insert(fid.to_string(), inner);
    }

    let mut uploaded_big_flags: BTreeMap<String, bool> = BTreeMap::new();
    for (fid, is_big) in snap.uploaded_big_flags {
        uploaded_big_flags.insert(fid.to_string(), is_big);
    }

    let mut media_sessions = BTreeSet::new();
    let mut media_sessions_by_dc: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
    let mut rpc_sessions = BTreeSet::new();
    let mut rpc_sessions_by_dc: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();

    for entry in &snap.audit_log {
        let is_upload_rpc = matches!(
            entry.rpc_name.as_str(),
            "upload.getFile"
                | "upload.getCdnFile"
                | "upload.saveFilePart"
                | "upload.saveBigFilePart"
        );
        if is_upload_rpc {
            media_sessions.insert(entry.session_id);
            media_sessions_by_dc
                .entry(entry.dc_id.to_string())
                .or_default()
                .insert(entry.session_id);
        } else if !entry.is_media_only && entry.rpc_name != "help.getConfig" {
            rpc_sessions.insert(entry.session_id);
            rpc_sessions_by_dc
                .entry(entry.dc_id.to_string())
                .or_default()
                .insert(entry.session_id);
        }
    }

    let mut auth_keys_b64: BTreeMap<String, String> = BTreeMap::new();
    for (kid, bytes) in snap.auth_keys {
        auth_keys_b64.insert(kid.to_string(), STANDARD.encode(bytes));
    }

    let mut channels_json: BTreeMap<String, Value> = BTreeMap::new();
    for (cid, ch) in snap.channels {
        channels_json.insert(
            cid.to_string(),
            serde_json::to_value(ch).unwrap_or(Value::Null),
        );
    }

    json!({
        "dc_ports": snap.dc_ports,
        "audit_log": snap.audit_log,
        "sent_records": sent_records,
        "forwarded_messages": forwarded_messages,
        "uploaded_parts": uploaded_parts,
        "uploaded_big_flags": uploaded_big_flags,
        "active_takeouts": snap.active_takeouts,
        "triggered_history": snap.triggered_history,
        "media_session_ids": media_sessions.into_iter().collect::<Vec<_>>(),
        "media_session_ids_by_dc": media_sessions_by_dc
            .into_iter()
            .map(|(k, s)| (k, s.into_iter().collect::<Vec<_>>()))
            .collect::<BTreeMap<_, _>>(),
        "rpc_session_ids": rpc_sessions.into_iter().collect::<Vec<_>>(),
        "rpc_session_ids_by_dc": rpc_sessions_by_dc
            .into_iter()
            .map(|(k, s)| (k, s.into_iter().collect::<Vec<_>>()))
            .collect::<BTreeMap<_, _>>(),
        "authorized_key_ids": snap.authorized_key_ids,
        "auth_keys": auth_keys_b64,
        "channels": channels_json,
        "self_user": snap.self_user,
    })
}

fn sent_record_to_json(rec: &MockSentRecord) -> Value {
    let entities_json = if rec.rpc_name == "messages.sendMultiMedia" {
        serde_json::to_value(&rec.album_entities).unwrap_or_else(|_| json!([]))
    } else {
        serde_json::to_value(&rec.entities).unwrap_or_else(|_| json!([]))
    };
    json!({
        "rpc": rec.rpc_name,
        "msg_id": rec.msg_id,
        "msg_ids": rec.msg_ids,
        "peer_kind": rec.to_peer_kind,
        "peer_id": rec.to_peer_id,
        "reply_to_msg_id": rec.reply_to_msg_id,
        "reply_to_top_id": rec.reply_to_top_id,
        "has_reply_to": rec.has_reply_to,
        "silent": rec.silent,
        "caption": rec.message.as_deref().unwrap_or(""),
        "captions": rec.album_captions,
        "entities": entities_json,
        "media_kind": rec.media_kind,
        "media_kinds": rec.album_media_kinds,
        "has_thumb": rec.has_thumb,
        "nosound_video": rec.nosound_video,
        "force_file": rec.force_file,
        "has_video_meta": rec.has_video_meta,
        "supports_streaming": rec.supports_streaming,
        "has_audio_meta": rec.has_audio_meta,
        "audio_duration_secs": rec.audio_duration_secs,
        "existing_media": rec.existing_media,
    })
}

fn forward_record_to_json(rec: &MockSentRecord) -> Value {
    json!({
        "msg_id": rec.msg_id,
        "msg_ids": rec.msg_ids,
        "from_peer_kind": rec.from_peer_kind,
        "from_peer_id": rec.from_peer_id,
        "source_msg_ids": rec.forwarded_msg_ids,
        "peer_kind": rec.to_peer_kind,
        "peer_id": rec.to_peer_id,
        "to_peer_kind": rec.to_peer_kind,
        "to_peer_id": rec.to_peer_id,
        "reply_to_msg_id": rec.reply_to_msg_id,
        "reply_to_top_id": rec.reply_to_top_id,
        "silent": rec.silent,
        "drop_author": rec.drop_author,
        "drop_media_captions": rec.drop_media_captions,
    })
}
