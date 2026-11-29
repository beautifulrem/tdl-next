mod media;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::{Response, StatusCode};
use http_body_util::Full;
use hyper::body::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::mock_dc::{
    MockChannelSpec, MockChatSpec, MockForumTopicSpec, MockTelegramCluster, MockUserSpec,
};

use super::{
    bad_request, decode_fixed_bytes, json_resp, parse_json, parse_json_value_or_empty_obj,
    parse_optional_json,
};

pub(super) use media::{handle_seed_file, handle_seed_message};

#[derive(Debug, Default, Deserialize)]
struct ResetRequest {
    seed_default: Option<bool>,
}

pub(super) async fn handle_reset(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let req: ResetRequest = match parse_optional_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    let seed_default = req.seed_default.unwrap_or(true);
    cluster.reset(true, seed_default).await;
    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PhotoIdInput {
    Tuple((i64, i32)),
    Obj { photo_id: i64, dc_id: i32 },
}

impl PhotoIdInput {
    fn into_pair(self) -> (i64, i32) {
        match self {
            Self::Tuple(pair) => pair,
            Self::Obj { photo_id, dc_id } => (photo_id, dc_id),
        }
    }
}

#[derive(Debug, Deserialize)]
struct SeedUserRequest {
    id: i64,
    access_hash: Option<i64>,
    username: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    phone: Option<String>,
    photo_id: Option<PhotoIdInput>,
    is_bot: Option<bool>,
    is_self: Option<bool>,
}

pub(super) async fn handle_seed_user(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let req: SeedUserRequest = match parse_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    let is_bot = req.is_bot.unwrap_or(false);
    let is_self = req.is_self.unwrap_or(false);
    let spec = MockUserSpec {
        id: req.id,
        access_hash: req.access_hash.unwrap_or(req.id.saturating_mul(111)),
        username: req.username.clone(),
        first_name: req.first_name.clone(),
        last_name: req.last_name.clone(),
        phone: req.phone.clone(),
        photo_id: req.photo_id.map(PhotoIdInput::into_pair),
    };
    cluster.seed_user_with_flags(spec, is_bot, is_self).await;
    if is_self {
        cluster
            .configure_auth(|cfg| {
                cfg.user_id = req.id;
                if req.username.is_some() {
                    cfg.username = req.username;
                }
                if req.first_name.is_some() {
                    cfg.first_name = req.first_name;
                }
                if req.last_name.is_some() {
                    cfg.last_name = req.last_name;
                }
                if req.phone.is_some() {
                    cfg.phone = req.phone;
                }
            })
            .await;
    }
    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

#[derive(Debug, Deserialize)]
struct SeedChatRequest {
    id: i64,
    title: String,
    noforwards: Option<bool>,
    photo_id: Option<PhotoIdInput>,
    participant_ids: Option<Vec<i64>>,
}

pub(super) async fn handle_seed_chat(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let req: SeedChatRequest = match parse_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    cluster
        .seed_chat(MockChatSpec {
            id: req.id,
            title: req.title,
            noforwards: req.noforwards.unwrap_or(false),
            photo_id: req.photo_id.map(PhotoIdInput::into_pair),
        })
        .await;
    if let Some(pids) = req.participant_ids {
        cluster.seed_chat_participants(req.id, pids).await;
    }
    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

#[derive(Debug, Deserialize)]
struct SeedChannelRequest {
    id: i64,
    access_hash: Option<i64>,
    title: Option<String>,
    username: Option<String>,
    broadcast: Option<bool>,
    megagroup: Option<bool>,
    forum: Option<bool>,
    noforwards: Option<bool>,
    photo_id: Option<PhotoIdInput>,
    unjoined: Option<bool>,
    forbidden: Option<bool>,
    linked_chat_id: Option<i64>,
}

pub(super) async fn handle_seed_channel(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let req: SeedChannelRequest = match parse_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    let snap = cluster.state_snapshot().await;
    let existing = snap.channels.get(&req.id);
    if req.forbidden.unwrap_or(false) {
        let title = req
            .title
            .clone()
            .or_else(|| existing.map(|c| c.title.clone()))
            .unwrap_or_else(|| format!("Forbidden {}", req.id));
        cluster.seed_forbidden_channel(req.id, title).await;
        return json_resp(StatusCode::OK, &json!({ "ok": true }));
    }

    let spec = MockChannelSpec {
        id: req.id,
        access_hash: req
            .access_hash
            .or_else(|| existing.map(|c| c.access_hash))
            .unwrap_or_else(|| req.id.saturating_mul(111)),
        title: req
            .title
            .or_else(|| existing.map(|c| c.title.clone()))
            .unwrap_or_else(|| format!("Channel {}", req.id)),
        username: match req.username {
            Some(u) if u.is_empty() => None,
            Some(u) => Some(u),
            None => existing.and_then(|c| c.username.clone()),
        },
        broadcast: req
            .broadcast
            .or_else(|| existing.map(|c| c.broadcast))
            .unwrap_or(true),
        megagroup: req
            .megagroup
            .or_else(|| existing.map(|c| c.megagroup))
            .unwrap_or(false),
        forum: req
            .forum
            .or_else(|| existing.map(|c| c.forum))
            .unwrap_or(false),
        noforwards: req
            .noforwards
            .or_else(|| existing.map(|c| c.noforwards))
            .unwrap_or(false),
        photo_id: req.photo_id.map(PhotoIdInput::into_pair),
    };
    cluster.seed_channel(spec).await;
    if let Some(unjoined) = req.unjoined {
        cluster.set_channel_unjoined(req.id, unjoined).await;
    }
    if let Some(linked_id) = req.linked_chat_id {
        cluster.set_channel_linked_chat(req.id, linked_id).await;
    }
    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

#[derive(Debug, Deserialize)]
struct ForumTopicDto {
    id: i32,
    title: String,
    top_message: Option<i32>,
    date: Option<i32>,
    closed: Option<bool>,
    pinned: Option<bool>,
    hidden: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct SeedForumTopicsRequest {
    channel_id: i64,
    topics: Vec<ForumTopicDto>,
}

pub(super) async fn handle_seed_forum_topics(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let req: SeedForumTopicsRequest = match parse_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    let topics = req
        .topics
        .into_iter()
        .map(|t| MockForumTopicSpec {
            id: t.id,
            title: t.title,
            top_message: t.top_message.unwrap_or(1),
            date: t.date.unwrap_or(1_700_000_000),
            closed: t.closed.unwrap_or(false),
            pinned: t.pinned.unwrap_or(false),
            hidden: t.hidden.unwrap_or(false),
        })
        .collect();
    cluster.seed_forum_topics(req.channel_id, topics).await;
    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ParticipantEntryInput {
    Id(i64),
    User(SeedUserRequest),
}

#[derive(Debug, Deserialize)]
struct SeedParticipantsRequest {
    channel_id: Option<i64>,
    chat_id: Option<i64>,
    bucket: Option<String>,
    user_ids: Option<Vec<ParticipantEntryInput>>,
    participants: Option<Vec<ParticipantEntryInput>>,
    recent: Option<Vec<ParticipantEntryInput>>,
    admins: Option<Vec<ParticipantEntryInput>>,
    kicked: Option<Vec<ParticipantEntryInput>>,
    banned: Option<Vec<ParticipantEntryInput>>,
    bots: Option<Vec<ParticipantEntryInput>>,
}

async fn resolve_participant_entries(
    entries: Vec<ParticipantEntryInput>,
    cluster: &MockTelegramCluster,
) -> Vec<i64> {
    let mut ids = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            ParticipantEntryInput::Id(uid) => ids.push(uid),
            ParticipantEntryInput::User(u) => {
                let uid = u.id;
                cluster
                    .upsert_participant_user(
                        uid,
                        u.access_hash,
                        u.username,
                        u.first_name,
                        u.last_name,
                        u.phone,
                        u.photo_id.map(PhotoIdInput::into_pair),
                        u.is_bot,
                        u.is_self,
                    )
                    .await;
                ids.push(uid);
            }
        }
    }
    ids
}

pub(super) async fn handle_seed_participants(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let req: SeedParticipantsRequest = match parse_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    let has_any_bucket = req.user_ids.is_some()
        || req.participants.is_some()
        || req.recent.is_some()
        || req.admins.is_some()
        || req.kicked.is_some()
        || req.banned.is_some()
        || req.bots.is_some();
    if !has_any_bucket {
        return bad_request(
            "missing participant list (expected user_ids or participants/recent/admins/kicked/banned/bots)"
                .to_string(),
        );
    }

    if let Some(ch_id) = req.channel_id {
        if let Some(entries) = req.user_ids {
            let bucket = req.bucket.as_deref().unwrap_or("recent");
            let uids = resolve_participant_entries(entries, cluster).await;
            cluster.seed_channel_participants(ch_id, bucket, uids).await;
        }
        for (bucket_name, opt_entries) in [
            ("recent", req.participants),
            ("recent", req.recent),
            ("admins", req.admins),
            ("kicked", req.kicked),
            ("banned", req.banned),
            ("bots", req.bots),
        ] {
            if let Some(entries) = opt_entries {
                let uids = resolve_participant_entries(entries, cluster).await;
                cluster
                    .seed_channel_participants(ch_id, bucket_name, uids)
                    .await;
            }
        }
        return json_resp(StatusCode::OK, &json!({ "ok": true }));
    }
    if let Some(chat_id) = req.chat_id {
        let entries = req
            .user_ids
            .or(req.participants)
            .or(req.recent)
            .unwrap_or_default();
        let uids = resolve_participant_entries(entries, cluster).await;
        cluster.seed_chat_participants(chat_id, uids).await;
        return json_resp(StatusCode::OK, &json!({ "ok": true }));
    }
    bad_request("either channel_id or chat_id is required".to_string())
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum BlockedKindInput {
    Num(i32),
    Name(String),
}

#[derive(Debug, Deserialize)]
struct SeedBlockedPeerRequest {
    kind: BlockedKindInput,
    id: i64,
}

pub(super) async fn handle_seed_blocked_peer(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let req: SeedBlockedPeerRequest = match parse_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    let kind = match req.kind {
        BlockedKindInput::Num(k) => match k {
            1..=3 => k,
            _ => return bad_request(format!("invalid blocked peer kind: {k}")),
        },
        BlockedKindInput::Name(ref s) => match s.to_ascii_lowercase().as_str() {
            "user" => 1,
            "chat" => 2,
            "channel" => 3,
            _ => return bad_request(format!("invalid blocked peer kind: {s}")),
        },
    };
    cluster.seed_blocked_peer(kind, req.id).await;
    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

#[derive(Debug, Deserialize)]
struct SeedAuthKeyRequest {
    auth_key_b64: String,
    dc_id: Option<i32>,
    authorized: Option<bool>,
}

pub(super) async fn handle_seed_auth_key(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let req: SeedAuthKeyRequest = match parse_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    let key_bytes = match decode_fixed_bytes::<256>(&req.auth_key_b64, "auth_key_b64") {
        Ok(k) => k,
        Err(e) => return bad_request(e),
    };
    let authorized = req.authorized.unwrap_or(true);
    let key_id = if let Some(dc) = req.dc_id {
        cluster
            .register_auth_key(key_bytes, Some(dc), authorized)
            .await
    } else {
        let mut kid = 0i64;
        for dc in [1, 2, 4] {
            kid = cluster
                .register_auth_key(key_bytes, Some(dc), authorized)
                .await;
        }
        kid
    };
    json_resp(
        StatusCode::OK,
        &json!({ "ok": true, "auth_key_id": key_id }),
    )
}

pub(super) async fn handle_auth_config(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let obj = match parse_json_value_or_empty_obj(bytes) {
        Ok(v) => v,
        Err(e) => return bad_request(e),
    };
    let Some(map) = obj.as_object() else {
        return bad_request("expected JSON object".to_string());
    };

    if let Some(v) = map.get("non_static_dc_options").and_then(Value::as_bool) {
        cluster
            .faults
            .update(|f| {
                f.non_static_dc_options = v;
            })
            .await;
    }

    let mut reset_polls = map
        .get("reset_qr_polls")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if let Some(b64) = map.get("srp_password_b64").and_then(Value::as_str)
        && STANDARD.decode(b64).is_err()
    {
        return bad_request("invalid srp_password_b64".to_string());
    }

    if let Some(su_val) = map.get("self_user")
        && !su_val.is_null()
        && !su_val.is_object()
    {
        return bad_request("self_user must be a JSON object".to_string());
    }
    let self_user_obj = map.get("self_user").and_then(Value::as_object);

    cluster
        .configure_auth(|cfg| {
            if let Some(v) = map.get("qr_polls_before_success").and_then(Value::as_u64) {
                cfg.qr_polls_before_success = v as usize;
                reset_polls = true;
            }
            if let Some(v) = map.get("require_2fa").and_then(Value::as_bool) {
                cfg.require_2fa = v;
                if !map.contains_key("qr_requires_2fa") {
                    cfg.qr_requires_2fa = v;
                }
            }
            if let Some(v) = map.get("qr_requires_2fa").and_then(Value::as_bool) {
                cfg.qr_requires_2fa = v;
            }
            if let Some(val) = map.get("expected_password") {
                if val.is_null() {
                    cfg.srp_password = None;
                } else if let Some(s) = val.as_str() {
                    cfg.srp_password = Some(s.as_bytes().to_vec());
                }
            }
            if let Some(val) = map.get("srp_password_b64") {
                if val.is_null() {
                    cfg.srp_password = None;
                } else if let Some(b64) = val.as_str()
                    && let Ok(decoded) = STANDARD.decode(b64)
                {
                    cfg.srp_password = Some(decoded);
                }
            }
            if let Some(val) = map.get("qr_migrate_dc") {
                cfg.qr_migrate_dc = val.as_i64().map(|n| n as i32);
            }
            if let Some(val) = map.get("phone_migrate_dc") {
                cfg.phone_migrate_dc = val.as_i64().map(|n| n as i32);
            }
            if let Some(s) = map.get("expected_phone_code").and_then(Value::as_str) {
                cfg.expected_phone_code = s.to_string();
            }
            if let Some(v) = map.get("enforce_auth_for_self").and_then(Value::as_bool) {
                cfg.enforce_auth_for_self = v;
            }
            if let Some(su) = self_user_obj {
                if let Some(v) = su
                    .get("id")
                    .or_else(|| su.get("user_id"))
                    .and_then(Value::as_i64)
                {
                    cfg.user_id = v;
                }
                if let Some(val) = su.get("username") {
                    cfg.username = val.as_str().map(ToString::to_string);
                }
                if let Some(val) = su.get("first_name") {
                    cfg.first_name = val.as_str().map(ToString::to_string);
                }
                if let Some(val) = su.get("last_name") {
                    cfg.last_name = val.as_str().map(ToString::to_string);
                }
                if let Some(val) = su.get("phone") {
                    cfg.phone = val.as_str().map(ToString::to_string);
                }
            }
            if let Some(v) = map.get("user_id").and_then(Value::as_i64) {
                cfg.user_id = v;
            }
            if let Some(val) = map.get("username") {
                cfg.username = val.as_str().map(ToString::to_string);
            }
            if let Some(val) = map.get("first_name") {
                cfg.first_name = val.as_str().map(ToString::to_string);
            }
            if let Some(val) = map.get("last_name") {
                cfg.last_name = val.as_str().map(ToString::to_string);
            }
            if let Some(val) = map.get("phone") {
                cfg.phone = val.as_str().map(ToString::to_string);
            }
        })
        .await;

    if reset_polls {
        cluster.reset_qr_polls();
    }

    let snap = cluster.state_snapshot().await;
    if self_user_obj.is_some()
        || map.contains_key("user_id")
        || map.contains_key("username")
        || map.contains_key("first_name")
        || map.contains_key("last_name")
        || map.contains_key("phone")
    {
        let su = snap.self_user;
        let access_hash = self_user_obj
            .and_then(|o| o.get("access_hash"))
            .and_then(Value::as_i64)
            .unwrap_or(su.access_hash);
        cluster
            .seed_user_with_flags(
                MockUserSpec {
                    id: su.id,
                    access_hash,
                    username: su.username,
                    first_name: su.first_name,
                    last_name: su.last_name,
                    phone: su.phone,
                    photo_id: None,
                },
                false,
                true,
            )
            .await;
    }

    json_resp(StatusCode::OK, &json!({ "ok": true }))
}
