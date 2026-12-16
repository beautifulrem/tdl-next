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

    let mut media_sessions = BTreeSet::new();
    let mut media_sessions_by_dc: BTreeMap<i32, BTreeSet<i64>> = BTreeMap::new();
    let mut rpc_sessions = BTreeSet::new();
    let mut rpc_sessions_by_dc: BTreeMap<i32, BTreeSet<i64>> = BTreeMap::new();

    for entry in &snap.audit_log {
        let is_upload_rpc = matches!(
            entry.rpc_name.as_str(),
            "upload.getFile"
                | "upload.getCdnFile"
                | "upload.saveFilePart"
                | "upload.saveBigFilePart"
        );
        let (sessions, by_dc) = if is_upload_rpc {
            (&mut media_sessions, &mut media_sessions_by_dc)
        } else if !entry.is_media_only && entry.rpc_name != "help.getConfig" {
            (&mut rpc_sessions, &mut rpc_sessions_by_dc)
        } else {
            continue;
        };
        sessions.insert(entry.session_id);
        by_dc
            .entry(entry.dc_id)
            .or_default()
            .insert(entry.session_id);
    }

    let mut state = json!({
        "dc_ports": snap.dc_ports,
        "audit_log": snap.audit_log,
        "uploaded_big_flags": snap.uploaded_big_flags,
        "active_takeouts": snap.active_takeouts,
        "triggered_history": snap.triggered_history,
        "media_session_ids": media_sessions,
        "media_session_ids_by_dc": media_sessions_by_dc,
        "rpc_session_ids": rpc_sessions,
        "rpc_session_ids_by_dc": rpc_sessions_by_dc,
        "authorized_key_ids": snap.authorized_key_ids,
        "channels": snap.channels,
        "self_user": snap.self_user,
    });
    // Move large values directly into the snapshot instead of serializing them twice.
    state["sent_records"] = Value::Array(sent_records);
    state["forwarded_messages"] = Value::Array(forwarded_messages);
    state["auth_keys"] = base64_map(snap.auth_keys);
    state["uploaded_parts"] = snap
        .uploaded_parts
        .into_iter()
        .map(|(fid, parts)| (fid.to_string(), base64_map(parts)))
        .collect();
    state
}

fn base64_map<K: ToString>(entries: impl IntoIterator<Item = (K, Vec<u8>)>) -> Value {
    entries
        .into_iter()
        .map(|(id, data)| (id.to_string(), STANDARD.encode(data)))
        .collect()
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
