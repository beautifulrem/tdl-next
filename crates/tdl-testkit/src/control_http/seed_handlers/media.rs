use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::{Response, StatusCode};
use http_body_util::Full;
use hyper::body::Bytes;
use serde::Deserialize;
use serde_json::json;

use crate::control_http::{bad_request, decode_fixed_bytes, json_resp, parse_json};
use crate::mock_dc::{
    MockFileSeedOptions, MockMessageExtras, MockMessageSpec, MockTelegramCluster,
};

#[derive(Debug, Deserialize)]
struct SeedMessageRequest {
    id: i32,
    peer_id: Option<i64>,
    peer_channel_id: Option<i64>,
    peer_chat_id: Option<i64>,
    peer_user_id: Option<i64>,
    grouped_id: Option<i64>,
    text: Option<String>,
    file_id: Option<i64>,
    file_name: Option<String>,
    dc_id: Option<i32>,
    file_ref_b64: Option<String>,
    file_reference_b64: Option<String>,
    date: Option<i32>,
    from_id: Option<i64>,
    reply_to_msg_id: Option<i32>,
    reply_to_top_id: Option<i32>,
    forum_topic: Option<bool>,
    noforwards: Option<bool>,
    service: Option<bool>,
    has_media: Option<bool>,
    is_photo: Option<bool>,
    media_kind: Option<String>,
    mime_type: Option<String>,
    views: Option<i32>,
    forwards: Option<i32>,
}

pub(in crate::control_http) async fn handle_seed_message(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let req: SeedMessageRequest = match parse_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    let Some(peer_id) = req
        .peer_id
        .or(req.peer_channel_id)
        .or(req.peer_chat_id)
        .or(req.peer_user_id)
    else {
        return bad_request(
            "one of peer_id, peer_channel_id, peer_chat_id, or peer_user_id is required"
                .to_string(),
        );
    };
    let file_ref = match req
        .file_ref_b64
        .as_ref()
        .or(req.file_reference_b64.as_ref())
    {
        Some(b64) => match STANDARD.decode(b64) {
            Ok(v) => v,
            Err(e) => return bad_request(format!("invalid file_ref_b64: {e}")),
        },
        None => Vec::new(),
    };
    let file_id = req.file_id.unwrap_or(0);
    let has_media = req.has_media.unwrap_or(file_id != 0);
    let is_photo = req
        .is_photo
        .unwrap_or_else(|| req.media_kind.as_deref() == Some("photo"));
    let spec = MockMessageSpec {
        id: req.id,
        peer_id,
        grouped_id: req.grouped_id,
        text: req.text.unwrap_or_default(),
        file_id,
        file_name: req
            .file_name
            .unwrap_or_else(|| format!("file_{}.bin", req.id)),
        dc_id: req.dc_id.unwrap_or(1),
        file_ref,
    };
    let extras = MockMessageExtras {
        date: req.date,
        from_id: req.from_id,
        reply_to_msg_id: req.reply_to_msg_id,
        reply_to_top_id: req.reply_to_top_id,
        forum_topic: req.forum_topic.unwrap_or(false),
        noforwards: req.noforwards.unwrap_or(false),
        service: req.service.unwrap_or(false),
        has_media,
        is_photo,
        mime_type: req.mime_type,
        views: req.views,
        forwards: req.forwards,
    };
    cluster.seed_message_rich(spec, extras).await;
    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

#[derive(Debug, Deserialize)]
struct DeterministicBytesSpec {
    size: usize,
    seed: u8,
    magic_prefix_b64: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SeedFileRequest {
    file_id: i64,
    bytes_b64: Option<String>,
    data_b64: Option<String>,
    deterministic: Option<DeterministicBytesSpec>,
    dc_id: Option<i32>,
    cdn_enabled: Option<bool>,
    cdn_corrupt_hash: Option<bool>,
    cdn_iv_b64: Option<String>,
    cdn_key_b64: Option<String>,
    file_token_b64: Option<String>,
    cdn_file_token_b64: Option<String>,
    reupload_token_b64: Option<String>,
    file_ref_b64: Option<String>,
    file_reference_b64: Option<String>,
    refreshed_ref_b64: Option<String>,
    refreshed_reference_b64: Option<String>,
    ref_expired: Option<bool>,
    peer_photo_id: Option<i64>,
    chat_id: Option<i64>,
    peer_id: Option<i64>,
    msg_id: Option<i32>,
    file_name: Option<String>,
    mime_type: Option<String>,
    date: Option<i32>,
    text: Option<String>,
    grouped_id: Option<i64>,
    reply_to_msg_id: Option<i32>,
    reply_to_top_id: Option<i32>,
    forum_topic: Option<bool>,
    noforwards: Option<bool>,
    is_photo: Option<bool>,
    media_kind: Option<String>,
    has_media: Option<bool>,
}

pub(in crate::control_http) async fn handle_seed_file(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let req: SeedFileRequest = match parse_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };

    let data = if let Some(ref b64) = req.bytes_b64.as_ref().or(req.data_b64.as_ref()) {
        match STANDARD.decode(b64) {
            Ok(v) => v,
            Err(e) => return bad_request(format!("invalid bytes_b64/data_b64: {e}")),
        }
    } else if let Some(ref det) = req.deterministic {
        let mut buf = MockTelegramCluster::deterministic_bytes(det.size, det.seed);
        if let Some(ref prefix_b64) = det.magic_prefix_b64 {
            let prefix = match STANDARD.decode(prefix_b64) {
                Ok(p) => p,
                Err(e) => return bad_request(format!("invalid magic_prefix_b64: {e}")),
            };
            let n = prefix.len().min(buf.len());
            buf[..n].copy_from_slice(&prefix[..n]);
        }
        buf
    } else {
        Vec::new()
    };

    let cdn_iv = match req.cdn_iv_b64 {
        Some(ref b64) => match decode_fixed_bytes::<16>(b64, "cdn_iv_b64") {
            Ok(iv) => Some(iv),
            Err(e) => return bad_request(e),
        },
        None => None,
    };
    let cdn_key = match req.cdn_key_b64 {
        Some(ref b64) => match decode_fixed_bytes::<32>(b64, "cdn_key_b64") {
            Ok(k) => Some(k),
            Err(e) => return bad_request(e),
        },
        None => None,
    };
    let file_token = match decode_opt_b64(
        req.file_token_b64
            .as_deref()
            .or(req.cdn_file_token_b64.as_deref()),
        "file_token_b64",
    ) {
        Ok(v) => v,
        Err(e) => return bad_request(e),
    };
    let reupload_token =
        match decode_opt_b64(req.reupload_token_b64.as_deref(), "reupload_token_b64") {
            Ok(v) => v,
            Err(e) => return bad_request(e),
        };
    let file_ref = match decode_opt_b64(
        req.file_ref_b64
            .as_deref()
            .or(req.file_reference_b64.as_deref()),
        "file_ref_b64",
    ) {
        Ok(v) => v,
        Err(e) => return bad_request(e),
    };
    let refreshed_ref = match decode_opt_b64(
        req.refreshed_ref_b64
            .as_deref()
            .or(req.refreshed_reference_b64.as_deref()),
        "refreshed_ref_b64",
    ) {
        Ok(v) => v,
        Err(e) => return bad_request(e),
    };

    if let Some(photo_id) = req.peer_photo_id {
        cluster.seed_peer_photo(photo_id, data.clone()).await;
    }

    let loc = cluster
        .seed_file_with_options(
            req.file_id,
            data,
            MockFileSeedOptions {
                dc_id: req.dc_id,
                cdn_enabled: req.cdn_enabled.unwrap_or(false),
                cdn_corrupt_hash: req.cdn_corrupt_hash.unwrap_or(false),
                cdn_key,
                cdn_iv,
                file_token,
                reupload_token,
                file_ref: file_ref.clone(),
                refreshed_ref,
                ref_expired: req.ref_expired.unwrap_or(false),
            },
        )
        .await;

    if req.msg_id.is_some() || req.chat_id.is_some() || req.peer_id.is_some() {
        let peer_id = req.chat_id.or(req.peer_id).unwrap_or(2001);
        let msg_id = req.msg_id.unwrap_or(11);
        let file_name = req
            .file_name
            .unwrap_or_else(|| format!("file_{}.bin", req.file_id));
        let text = req.text.unwrap_or_else(|| format!("File {file_name}"));
        cluster
            .seed_message_rich(
                MockMessageSpec {
                    id: msg_id,
                    peer_id,
                    grouped_id: req.grouped_id,
                    text,
                    file_id: req.file_id,
                    file_name,
                    dc_id: req.dc_id.unwrap_or(1),
                    file_ref: file_ref.unwrap_or_default(),
                },
                MockMessageExtras {
                    date: req.date,
                    from_id: None,
                    reply_to_msg_id: req.reply_to_msg_id,
                    reply_to_top_id: req.reply_to_top_id,
                    forum_topic: req.forum_topic.unwrap_or(false),
                    noforwards: req.noforwards.unwrap_or(false),
                    service: false,
                    has_media: req.has_media.unwrap_or(true),
                    is_photo: req
                        .is_photo
                        .unwrap_or_else(|| req.media_kind.as_deref() == Some("photo")),
                    mime_type: req.mime_type,
                    views: None,
                    forwards: None,
                },
            )
            .await;
    }

    match loc {
        tdl_protocol::FileLocation::Document {
            dc_id,
            id,
            access_hash,
            file_reference,
            ..
        } => json_resp(
            StatusCode::OK,
            &json!({
                "ok": true,
                "location": {
                    "kind": "document",
                    "dc_id": dc_id,
                    "id": id,
                    "access_hash": access_hash,
                    "file_reference_b64": STANDARD.encode(file_reference),
                }
            }),
        ),
        _ => json_resp(StatusCode::OK, &json!({ "ok": true })),
    }
}

fn decode_opt_b64(val: Option<&str>, field: &str) -> Result<Option<Vec<u8>>, String> {
    match val {
        Some(b64) => STANDARD
            .decode(b64)
            .map(Some)
            .map_err(|e| format!("invalid {field}: {e}")),
        None => Ok(None),
    }
}
