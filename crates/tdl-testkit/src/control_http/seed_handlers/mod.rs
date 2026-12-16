mod media;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::mock_dc::{MockChannelSpec, MockForumTopicSpec, MockTelegramCluster, MockUserSpec};

use super::{
    ControlError::BadRequest, ControlResult, decode_fixed_bytes, parse_json, parse_json_object,
    parse_optional_json,
};

pub(super) use media::{handle_seed_file, handle_seed_message, handle_seed_messages};

#[derive(Debug, Default, Deserialize)]
struct ResetRequest {
    seed_default: Option<bool>,
}

pub(super) async fn handle_reset(bytes: &[u8], cluster: &MockTelegramCluster) -> ControlResult {
    let req: ResetRequest = parse_optional_json(bytes)?;
    let seed_default = req.seed_default.unwrap_or(true);
    cluster.reset(true, seed_default).await;
    Ok(json!({ "ok": true }))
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

pub(super) async fn handle_seed_user(bytes: &[u8], cluster: &MockTelegramCluster) -> ControlResult {
    let req: SeedUserRequest = parse_json(bytes)?;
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
    Ok(json!({ "ok": true }))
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
    // Omitted fields preserve the link. Explicit null unlinks the discussion.
    #[serde(default, deserialize_with = "linked_chat_update")]
    linked_chat_id: Option<Option<i64>>,
}

fn linked_chat_update<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<i64>>, D::Error> {
    Option::<i64>::deserialize(deserializer).map(Some)
}

pub(super) async fn handle_seed_channel(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> ControlResult {
    let req: SeedChannelRequest = parse_json(bytes)?;
    let snap = cluster.state_snapshot().await;
    let existing = snap.channels.get(&req.id);
    match req.linked_chat_id {
        Some(Some(id)) => cluster.set_channel_linked_chat(req.id, id).await,
        Some(None) => cluster.clear_channel_linked_chat(req.id).await,
        None => {}
    }
    if req.forbidden.unwrap_or(false) {
        let title = req
            .title
            .clone()
            .or_else(|| existing.map(|c| c.title.clone()))
            .unwrap_or_else(|| format!("Forbidden {}", req.id));
        cluster.seed_forbidden_channel(req.id, title).await;
        return Ok(json!({ "ok": true }));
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
        photo_id: req
            .photo_id
            .map(PhotoIdInput::into_pair)
            .or_else(|| existing.and_then(|c| c.photo_id)),
    };
    cluster.seed_channel(spec).await;
    if let Some(unjoined) = req.unjoined {
        cluster.set_channel_unjoined(req.id, unjoined).await;
    }
    Ok(json!({ "ok": true }))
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
) -> ControlResult {
    let req: SeedForumTopicsRequest = parse_json(bytes)?;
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
    Ok(json!({ "ok": true }))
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
    // Full channel snapshots also drop omitted buckets, including explicit bot overrides.
    #[serde(default)]
    replace: bool,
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
) -> ControlResult {
    let req: SeedParticipantsRequest = parse_json(bytes)?;
    let has_any_bucket = req.user_ids.is_some()
        || req.participants.is_some()
        || req.recent.is_some()
        || req.admins.is_some()
        || req.kicked.is_some()
        || req.banned.is_some()
        || req.bots.is_some();
    if !has_any_bucket {
        return Err(BadRequest(
            "missing participant list (expected user_ids or participants/recent/admins/kicked/banned/bots)"
                .to_string(),
        ));
    }

    if let Some(ch_id) = req.channel_id {
        let mut buckets = Vec::new();
        for (bucket_name, opt_entries) in [
            (req.bucket.as_deref().unwrap_or("recent"), req.user_ids),
            ("recent", req.participants),
            ("recent", req.recent),
            ("admins", req.admins),
            ("kicked", req.kicked),
            ("banned", req.banned),
            ("bots", req.bots),
        ] {
            if let Some(entries) = opt_entries {
                let uids = resolve_participant_entries(entries, cluster).await;
                buckets.push((bucket_name.to_owned(), uids));
            }
        }
        cluster
            .update_channel_participants(ch_id, req.replace, buckets)
            .await;
        return Ok(json!({ "ok": true }));
    }
    if let Some(chat_id) = req.chat_id {
        let entries = req
            .user_ids
            .or(req.participants)
            .or(req.recent)
            .unwrap_or_default();
        let uids = resolve_participant_entries(entries, cluster).await;
        cluster.seed_chat_participants(chat_id, uids).await;
        return Ok(json!({ "ok": true }));
    }
    Err(BadRequest(
        "either channel_id or chat_id is required".to_string(),
    ))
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
) -> ControlResult {
    let req: SeedBlockedPeerRequest = parse_json(bytes)?;
    let kind = match req.kind {
        BlockedKindInput::Num(k) => match k {
            1..=3 => k,
            _ => return Err(BadRequest(format!("invalid blocked peer kind: {k}"))),
        },
        BlockedKindInput::Name(ref s) => match s.to_ascii_lowercase().as_str() {
            "user" => 1,
            "chat" => 2,
            "channel" => 3,
            _ => return Err(BadRequest(format!("invalid blocked peer kind: {s}"))),
        },
    };
    cluster.seed_blocked_peer(kind, req.id).await;
    Ok(json!({ "ok": true }))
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
) -> ControlResult {
    let req: SeedAuthKeyRequest = parse_json(bytes)?;
    let key_bytes = decode_fixed_bytes::<256>(&req.auth_key_b64, "auth_key_b64")?;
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
    Ok(json!({ "ok": true, "auth_key_id": key_id }))
}

fn apply_self_user_fields(
    cfg: &mut crate::mock_dc::MockAuthConfig,
    obj: &serde_json::Map<String, Value>,
    accept_id_alias: bool,
) -> bool {
    let uid = if accept_id_alias {
        obj.get("id").or_else(|| obj.get("user_id"))
    } else {
        obj.get("user_id")
    };
    if let Some(v) = uid.and_then(Value::as_i64) {
        cfg.user_id = v;
    }
    let mut supplied = uid.is_some();
    for (key, field) in [
        ("username", &mut cfg.username),
        ("first_name", &mut cfg.first_name),
        ("last_name", &mut cfg.last_name),
        ("phone", &mut cfg.phone),
    ] {
        if let Some(value) = obj.get(key) {
            *field = value.as_str().map(str::to_owned);
            supplied = true;
        }
    }
    supplied
}

#[cfg(test)]
#[tokio::test]
async fn rejected_mock_configuration_leaves_endpoint_settings_unchanged() {
    let cluster = MockTelegramCluster::start().await;
    for malformed in [json!({"self_user": 1}), json!({"srp_password_b64": "!"})] {
        let mut change = malformed;
        change["non_static_dc_options"] = json!(true);
        let reply = handle_auth_config(change.to_string().as_bytes(), &cluster).await;
        assert!(matches!(reply, Err(BadRequest(_))));
        assert!(!cluster.faults.snapshot().await.non_static_dc_options);
    }
}

pub(super) async fn handle_auth_config(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> ControlResult {
    let map = &parse_json_object(bytes)?;
    let password = match map.get("srp_password_b64") {
        Some(Value::Null) => Some(None),
        Some(Value::String(encoded)) => match STANDARD.decode(encoded) {
            Ok(decoded) => Some(Some(decoded)),
            Err(_) => return Err(BadRequest("invalid srp_password_b64".to_string())),
        },
        _ => match map.get("expected_password") {
            Some(Value::Null) => Some(None),
            Some(Value::String(s)) => Some(Some(s.as_bytes().to_vec())),
            _ => None,
        },
    };
    let self_user_obj = match map.get("self_user") {
        None | Some(Value::Null) => None,
        Some(Value::Object(obj)) => Some(obj),
        _ => return Err(BadRequest("self_user must be a JSON object".to_string())),
    };
    let reset_polls = map
        .get("reset_qr_polls")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let polls = map.get("qr_polls_before_success").and_then(Value::as_u64);

    // Validate the whole request before mutating either registry.
    if let Some(value) = map.get("non_static_dc_options").and_then(Value::as_bool) {
        cluster
            .faults
            .update(|f| f.non_static_dc_options = value)
            .await;
    }
    let mut updated_self: Option<MockUserSpec> = None;

    cluster
        .configure_auth(|cfg| {
            if let Some(v) = polls {
                cfg.qr_polls_before_success = v as usize;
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
            if let Some(value) = password {
                cfg.srp_password = value;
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
                apply_self_user_fields(cfg, su, true);
            }
            let top_level_user = apply_self_user_fields(cfg, map, false);
            if top_level_user || self_user_obj.is_some() {
                let access_hash = self_user_obj
                    .and_then(|o| o.get("access_hash"))
                    .and_then(Value::as_i64)
                    .unwrap_or(999_999);
                updated_self = Some(MockUserSpec {
                    id: cfg.user_id,
                    access_hash,
                    username: cfg.username.clone(),
                    first_name: cfg.first_name.clone(),
                    last_name: cfg.last_name.clone(),
                    phone: cfg.phone.clone(),
                    photo_id: None,
                });
            }
        })
        .await;

    if reset_polls || polls.is_some() {
        cluster.reset_qr_polls();
    }

    if let Some(spec) = updated_self {
        let is_bot = self_user_obj
            .and_then(|o| o.get("is_bot"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        cluster.seed_user_with_flags(spec, is_bot, true).await;
    }

    Ok(json!({ "ok": true }))
}
