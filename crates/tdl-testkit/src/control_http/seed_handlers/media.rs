use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::json;
use tdl_protocol::PeerIdKind;

use crate::control_http::{
    ControlError::BadRequest, ControlResult, decode_fixed_bytes, parse_json,
};
use crate::mock_dc::{
    MockFileSeedOptions, MockMessageExtras, MockMessageSpec, MockTelegramCluster, SeededMessage,
};

#[derive(Debug, Deserialize)]
struct MessagePeer {
    peer_id: Option<i64>,
    peer_channel_id: Option<i64>,
    peer_chat_id: Option<i64>,
    peer_user_id: Option<i64>,
}

impl MessagePeer {
    fn resolve(self) -> Result<(Option<PeerIdKind>, i64), String> {
        let mut typed = [
            self.peer_channel_id.map(|id| (PeerIdKind::Channel, id)),
            self.peer_chat_id.map(|id| (PeerIdKind::Chat, id)),
            self.peer_user_id.map(|id| (PeerIdKind::User, id)),
        ]
        .into_iter()
        .flatten();
        if let Some((kind, id)) = typed.next() {
            if typed.next().is_some() || self.peer_id.is_some_and(|raw| raw != id) {
                return Err("conflicting message peers".into());
            }
            return Ok((Some(kind), id));
        }
        self.peer_id.map(|id| (None, id)).ok_or_else(|| {
            "one of peer_id, peer_channel_id, peer_chat_id, or peer_user_id is required".into()
        })
    }
}

#[derive(Debug, Deserialize)]
struct SeedMessageRequest {
    id: i32,
    #[serde(flatten)]
    peer: MessagePeer,
    grouped_id: Option<i64>,
    text: Option<String>,
    file_id: Option<i64>,
    file_name: Option<String>,
    dc_id: Option<i32>,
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
) -> ControlResult {
    let message = message_parts(parse_json(bytes)?)?;
    cluster.seed_dialog_message(message).await;
    Ok(json!({ "ok": true }))
}

pub(in crate::control_http) async fn handle_seed_messages(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> ControlResult {
    #[derive(Deserialize)]
    struct ChatMessages {
        #[serde(flatten)]
        peer: MessagePeer,
        messages: Vec<SeedMessageRequest>,
    }
    let req: ChatMessages = parse_json(bytes)?;
    let (mut kind, peer_id) = req.peer.resolve()?;
    let mut messages = Vec::with_capacity(req.messages.len());
    for msg in req.messages {
        let message = message_parts(msg)?;
        if message.spec.peer_id != peer_id || kind.zip(message.kind).is_some_and(|(a, b)| a != b) {
            return Err(BadRequest("message belongs to a different chat".into()));
        }
        kind = kind.or(message.kind);
        messages.push(message);
    }
    for message in &mut messages {
        message.kind = kind;
    }
    cluster.replace_chat_messages(peer_id, kind, messages).await;
    Ok(json!({ "ok": true }))
}

fn message_parts(req: SeedMessageRequest) -> Result<SeededMessage, String> {
    let (kind, peer_id) = req.peer.resolve()?;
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
        ..Default::default()
    };
    Ok(SeededMessage { kind, spec, extras })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedFileRequest {
    file_id: i64,
    data_b64: Option<String>,
    dc_id: Option<i32>,
    cdn_enabled: Option<bool>,
    cdn_corrupt_hash: Option<bool>,
    cdn_iv_b64: Option<String>,
    cdn_key_b64: Option<String>,
    cdn_file_token_b64: Option<String>,
    file_reference_b64: Option<String>,
    refreshed_reference_b64: Option<String>,
    ref_expired: Option<bool>,
}

impl SeedFileRequest {
    fn decode(self) -> Result<(i64, Vec<u8>, MockFileSeedOptions), String> {
        let data = decode_opt_b64(self.data_b64.as_deref(), "data_b64")?.unwrap_or_default();
        let options = MockFileSeedOptions {
            dc_id: self.dc_id,
            cdn_enabled: self.cdn_enabled.unwrap_or(false),
            cdn_corrupt_hash: self.cdn_corrupt_hash.unwrap_or(false),
            cdn_iv: self
                .cdn_iv_b64
                .as_deref()
                .map(|v| decode_fixed_bytes(v, "cdn_iv_b64"))
                .transpose()?,
            cdn_key: self
                .cdn_key_b64
                .as_deref()
                .map(|v| decode_fixed_bytes(v, "cdn_key_b64"))
                .transpose()?,
            file_token: decode_opt_b64(self.cdn_file_token_b64.as_deref(), "cdn_file_token_b64")?,
            file_ref: decode_opt_b64(self.file_reference_b64.as_deref(), "file_reference_b64")?,
            refreshed_ref: decode_opt_b64(
                self.refreshed_reference_b64.as_deref(),
                "refreshed_reference_b64",
            )?,
            ref_expired: self.ref_expired.unwrap_or(false),
        };
        Ok((self.file_id, data, options))
    }
}

pub(in crate::control_http) async fn handle_seed_file(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> ControlResult {
    let (file_id, data, options) = parse_json::<SeedFileRequest>(bytes)?.decode()?;
    let loc = cluster.seed_file_with_options(file_id, data, options).await;

    match loc {
        tdl_protocol::FileLocation::Document {
            dc_id,
            id,
            access_hash,
            file_reference,
            ..
        } => Ok(json!({
            "ok": true,
            "location": {
                "kind": "document",
                "dc_id": dc_id,
                "id": id,
                "access_hash": access_hash,
                "file_reference_b64": STANDARD.encode(file_reference),
            }
        })),
        _ => Ok(json!({ "ok": true })),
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
