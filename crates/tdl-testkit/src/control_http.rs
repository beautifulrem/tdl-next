use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use grammers_tl_types::{self as tl, Identifiable};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::mock_dc::{
    GenericFaultAction, GenericFaultRule, MockChannelSpec, MockChatSpec, MockClusterStateSnapshot,
    MockFileSeedOptions, MockForumTopicSpec, MockMessageExtras, MockMessageSpec, MockSentRecord,
    MockTelegramCluster, MockUserSpec,
};

/// Startup readiness payload printed as single-line JSON by `tdl-mock-dc`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlStartupInfo {
    pub control_url: String,
    pub dc1_endpoint: String,
    pub dc_pubkey_pem: String,
    pub cdn_pubkey_pem: String,
    pub dc_ports: HashMap<String, u16>,
}

/// Loopback HTTP/1.1 + JSON control plane server wrapping a [`MockTelegramCluster`].
pub struct ControlServer {
    addr: SocketAddr,
    cluster: Arc<MockTelegramCluster>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for ControlServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlServer")
            .field("addr", &self.addr)
            .finish()
    }
}

impl ControlServer {
    /// Binds and starts the HTTP/JSON control server on `addr` (`127.0.0.1:0` supported).
    pub async fn start(
        addr: SocketAddr,
        cluster: Arc<MockTelegramCluster>,
    ) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let cluster_clone = Arc::clone(&cluster);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => {
                        break;
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            break;
                        };
                        let cl = Arc::clone(&cluster_clone);
                        tokio::spawn(async move {
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let cl_inner = Arc::clone(&cl);
                                async move {
                                    Ok::<_, std::convert::Infallible>(
                                        handle_http(req, cl_inner).await,
                                    )
                                }
                            });
                            let io = TokioIo::new(stream);
                            let _ = http1::Builder::new().serve_connection(io, svc).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr: local_addr,
            cluster,
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn control_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn startup_info(&self) -> ControlStartupInfo {
        ControlStartupInfo {
            control_url: self.control_url(),
            dc1_endpoint: self.cluster.dc1_primary.addr.to_string(),
            dc_pubkey_pem: self.cluster.dc_public_key_pem().to_string(),
            cdn_pubkey_pem: self.cluster.cdn_public_key_pem().to_string(),
            dc_ports: self.cluster.dc_ports(),
        }
    }

    /// Gracefully stops accepting new control connections and awaits server loop exit.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn handle_http(
    req: Request<Incoming>,
    cluster: Arc<MockTelegramCluster>,
) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if path == "/v1/health" {
        if method != Method::GET {
            return method_not_allowed();
        }
        return json_resp(StatusCode::OK, &json!({ "ok": true }));
    }

    if path == "/v1/state" {
        if method != Method::GET {
            return method_not_allowed();
        }
        let snap = cluster.state_snapshot().await;
        return json_resp(StatusCode::OK, &snapshot_to_json(snap));
    }

    let body_bytes = match req.into_body().collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) => return bad_request(format!("failed to read body: {e}")),
    };

    if method != Method::POST {
        return match path.as_str() {
            "/v1/reset"
            | "/v1/seed/default"
            | "/v1/seed/user"
            | "/v1/seed/chat"
            | "/v1/seed/channel"
            | "/v1/seed/message"
            | "/v1/seed/file"
            | "/v1/seed/forum_topics"
            | "/v1/seed/participants"
            | "/v1/seed/blocked_peer"
            | "/v1/seed/auth_key"
            | "/v1/auth_config"
            | "/v1/faults/add"
            | "/v1/faults/clear"
            | "/v1/audit/clear"
            | "/v1/sent/clear"
            | "/v1/forwarded/clear"
            | "/v1/uploaded/clear" => method_not_allowed(),
            _ => not_found(),
        };
    }

    match path.as_str() {
        "/v1/reset" => handle_reset(&body_bytes, &cluster).await,
        "/v1/seed/default" => {
            cluster.seed_default_e2e().await;
            json_resp(StatusCode::OK, &json!({ "ok": true }))
        }
        "/v1/seed/user" => handle_seed_user(&body_bytes, &cluster).await,
        "/v1/seed/chat" => handle_seed_chat(&body_bytes, &cluster).await,
        "/v1/seed/channel" => handle_seed_channel(&body_bytes, &cluster).await,
        "/v1/seed/message" => handle_seed_message(&body_bytes, &cluster).await,
        "/v1/seed/file" => handle_seed_file(&body_bytes, &cluster).await,
        "/v1/seed/forum_topics" => handle_seed_forum_topics(&body_bytes, &cluster).await,
        "/v1/seed/participants" => handle_seed_participants(&body_bytes, &cluster).await,
        "/v1/seed/blocked_peer" => handle_seed_blocked_peer(&body_bytes, &cluster).await,
        "/v1/seed/auth_key" => handle_seed_auth_key(&body_bytes, &cluster).await,
        "/v1/auth_config" => handle_auth_config(&body_bytes, &cluster).await,
        "/v1/faults/add" => handle_faults_add(&body_bytes, &cluster).await,
        "/v1/faults/clear" => handle_faults_clear(&body_bytes, &cluster).await,
        "/v1/audit/clear" => {
            cluster.clear_audit_log().await;
            json_resp(StatusCode::OK, &json!({ "ok": true }))
        }
        "/v1/sent/clear" => handle_sent_clear(&body_bytes, &cluster).await,
        "/v1/forwarded/clear" => {
            cluster.clear_forwarded().await;
            json_resp(StatusCode::OK, &json!({ "ok": true }))
        }
        "/v1/uploaded/clear" => {
            cluster.clear_uploaded().await;
            json_resp(StatusCode::OK, &json!({ "ok": true }))
        }
        _ => not_found(),
    }
}

fn parse_optional_json<T: for<'de> Deserialize<'de> + Default>(bytes: &[u8]) -> Result<T, String> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes).map_err(|e| format!("invalid JSON: {e}"))
}

fn parse_json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("invalid JSON: {e}"))
}

fn parse_json_value_or_empty_obj(bytes: &[u8]) -> Result<Value, String> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    let val: Value = serde_json::from_slice(bytes).map_err(|e| format!("invalid JSON: {e}"))?;
    if !val.is_object() {
        return Err("expected JSON object".to_string());
    }
    Ok(val)
}

#[derive(Debug, Default, Deserialize)]
struct ResetRequest {
    seed_default: Option<bool>,
}

async fn handle_reset(bytes: &[u8], cluster: &MockTelegramCluster) -> Response<Full<Bytes>> {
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

async fn handle_seed_user(bytes: &[u8], cluster: &MockTelegramCluster) -> Response<Full<Bytes>> {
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

async fn handle_seed_chat(bytes: &[u8], cluster: &MockTelegramCluster) -> Response<Full<Bytes>> {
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

async fn handle_seed_channel(bytes: &[u8], cluster: &MockTelegramCluster) -> Response<Full<Bytes>> {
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

async fn handle_seed_message(bytes: &[u8], cluster: &MockTelegramCluster) -> Response<Full<Bytes>> {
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

async fn handle_seed_file(bytes: &[u8], cluster: &MockTelegramCluster) -> Response<Full<Bytes>> {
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
    let file_token = match req
        .file_token_b64
        .as_ref()
        .or(req.cdn_file_token_b64.as_ref())
    {
        Some(b64) => match STANDARD.decode(b64) {
            Ok(v) => Some(v),
            Err(e) => return bad_request(format!("invalid file_token_b64: {e}")),
        },
        None => None,
    };
    let reupload_token = match req.reupload_token_b64 {
        Some(ref b64) => match STANDARD.decode(b64) {
            Ok(v) => Some(v),
            Err(e) => return bad_request(format!("invalid reupload_token_b64: {e}")),
        },
        None => None,
    };
    let file_ref = match req
        .file_ref_b64
        .as_ref()
        .or(req.file_reference_b64.as_ref())
    {
        Some(b64) => match STANDARD.decode(b64) {
            Ok(v) => Some(v),
            Err(e) => return bad_request(format!("invalid file_ref_b64: {e}")),
        },
        None => None,
    };
    let refreshed_ref = match req
        .refreshed_ref_b64
        .as_ref()
        .or(req.refreshed_reference_b64.as_ref())
    {
        Some(b64) => match STANDARD.decode(b64) {
            Ok(v) => Some(v),
            Err(e) => return bad_request(format!("invalid refreshed_ref_b64: {e}")),
        },
        None => None,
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

async fn handle_seed_forum_topics(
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

async fn handle_seed_participants(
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
        if let Some(entries) = req.participants {
            let uids = resolve_participant_entries(entries, cluster).await;
            cluster
                .seed_channel_participants(ch_id, "recent", uids)
                .await;
        }
        if let Some(entries) = req.recent {
            let uids = resolve_participant_entries(entries, cluster).await;
            cluster
                .seed_channel_participants(ch_id, "recent", uids)
                .await;
        }
        if let Some(entries) = req.admins {
            let uids = resolve_participant_entries(entries, cluster).await;
            cluster
                .seed_channel_participants(ch_id, "admins", uids)
                .await;
        }
        if let Some(entries) = req.kicked {
            let uids = resolve_participant_entries(entries, cluster).await;
            cluster
                .seed_channel_participants(ch_id, "kicked", uids)
                .await;
        }
        if let Some(entries) = req.banned {
            let uids = resolve_participant_entries(entries, cluster).await;
            cluster
                .seed_channel_participants(ch_id, "banned", uids)
                .await;
        }
        if let Some(entries) = req.bots {
            let uids = resolve_participant_entries(entries, cluster).await;
            cluster.seed_channel_participants(ch_id, "bots", uids).await;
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

async fn handle_seed_blocked_peer(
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

async fn handle_seed_auth_key(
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

async fn handle_auth_config(bytes: &[u8], cluster: &MockTelegramCluster) -> Response<Full<Bytes>> {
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

async fn handle_faults_add(bytes: &[u8], cluster: &MockTelegramCluster) -> Response<Full<Bytes>> {
    let obj = match parse_json_value_or_empty_obj(bytes) {
        Ok(v) => v,
        Err(e) => return bad_request(e),
    };
    let Some(map) = obj.as_object() else {
        return bad_request("expected JSON object".to_string());
    };

    if map.contains_key("rpc_name") {
        let rule = match parse_generic_rule(&obj) {
            Ok(r) => r,
            Err(e) => return bad_request(e),
        };
        cluster
            .faults
            .update(|f| {
                f.generic_rules.push(rule);
            })
            .await;
        return json_resp(StatusCode::OK, &json!({ "ok": true }));
    }

    if let Some(fault_type) = map.get("type").and_then(Value::as_str) {
        return apply_named_fault(fault_type, map, cluster).await;
    }

    let mut parsed_expired_refs = Vec::new();
    if let Some(arr) = map.get("expired_file_refs_b64").and_then(Value::as_array) {
        for item in arr {
            let Some(b64) = item.as_str() else {
                return bad_request("expired_file_refs_b64 items must be strings".to_string());
            };
            match STANDARD.decode(b64) {
                Ok(v) => parsed_expired_refs.push(v),
                Err(e) => return bad_request(format!("invalid expired_file_refs_b64: {e}")),
            }
        }
    }

    cluster
        .faults
        .update(|f| {
            if let Some(ms) = map.get("chunk_delay_ms").and_then(Value::as_u64) {
                f.chunk_delay = Some(Duration::from_millis(ms));
            }
            if let Some(ms) = map.get("upload_delay_ms").and_then(Value::as_u64) {
                f.upload_delay = Some(Duration::from_millis(ms));
            }
            if let Some(m) = map.get("migrate_file_to_dc").and_then(Value::as_object) {
                for (k, v) in m {
                    if let (Ok(fid), Some(dc)) = (k.parse::<i64>(), v.as_i64()) {
                        f.migrate_file_to_dc.insert(fid, dc as i32);
                    }
                }
            }
            for r in parsed_expired_refs {
                f.expired_file_refs.insert(r);
            }
            if let Some(arr) = map.get("expired_peer_photos").and_then(Value::as_array) {
                for item in arr {
                    if let Some(id) = item.as_i64() {
                        f.expired_peer_photos.insert(id);
                    }
                }
            }
            if let Some(arr) = map.get("cdn_redirect_files").and_then(Value::as_array) {
                for item in arr {
                    if let Some(fid) = item.as_i64() {
                        f.cdn_redirect_files.insert(fid);
                    }
                }
            }
            if let Some(arr) = map.get("tamper_cdn_offsets").and_then(Value::as_array) {
                for item in arr {
                    if let Some(off) = item.as_i64() {
                        f.tamper_cdn_offsets.insert(off);
                    }
                }
            }
            if let Some(m) = map.get("truncate_cdn_offsets").and_then(Value::as_object) {
                for (k, v) in m {
                    if let (Ok(off), Some(len)) = (k.parse::<i64>(), v.as_u64()) {
                        f.truncate_cdn_offsets.insert(off, len as usize);
                    }
                }
            }
            if let Some(v) = map.get("omit_cdn_hashes").and_then(Value::as_bool) {
                f.omit_cdn_hashes = v;
            }
            if let Some(v) = map
                .get("partial_cdn_hashes_max_blocks")
                .and_then(Value::as_u64)
            {
                f.partial_cdn_hashes_max_blocks = Some(v as usize);
            }
            if let Some(v) = map
                .get("omit_cdn_hashes_from_offset")
                .and_then(Value::as_i64)
            {
                f.omit_cdn_hashes_from_offset = Some(v);
            }
            if let Some(v) = map.get("require_reupload_once").and_then(Value::as_bool) {
                f.require_reupload_once = v;
            }
            if let Some(v) = map.get("evict_cdn_auth_key_once").and_then(Value::as_bool) {
                f.evict_cdn_auth_key_once = v;
            }
            if let Some(v) = map.get("non_static_dc_options").and_then(Value::as_bool) {
                f.non_static_dc_options = v;
            }
            if let Some(v) = map.get("chat_forwards_restricted").and_then(Value::as_bool) {
                f.chat_forwards_restricted = v;
            }
            if let Some(v) = map.get("drop_author_forbidden").and_then(Value::as_bool) {
                f.drop_author_forbidden = v;
            }
            if let Some(v) = map.get("chat_write_forbidden").and_then(Value::as_bool) {
                f.chat_write_forbidden = v;
            }
            if let Some(arr) = map
                .get("chat_write_forbidden_peers")
                .and_then(Value::as_array)
            {
                for item in arr {
                    if let Some(id) = item.as_i64() {
                        f.chat_write_forbidden_peers.insert(id);
                    }
                }
            }
            if let Some(arr) = map
                .get("chat_admin_required_filters")
                .and_then(Value::as_array)
            {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        f.chat_admin_required_filters.insert(s.to_string());
                    }
                }
            }
            if let Some(v) = map.get("next_takeout_init_delay").and_then(Value::as_u64) {
                f.next_takeout_init_delay = Some(v as u32);
            }
            if let Some(v) = map.get("next_slowmode_wait").and_then(Value::as_u64) {
                f.next_slowmode_wait = Some(v as u32);
            }
            if let Some(v) = map
                .get("drop_tcp_after_get_file_requests")
                .and_then(Value::as_u64)
            {
                f.drop_tcp_after_get_file_requests = Some(v as usize);
            }
            if let Some(v) = map
                .get("drop_tcp_after_save_part_requests")
                .and_then(Value::as_u64)
            {
                f.drop_tcp_after_save_part_requests = Some(v as usize);
            }
            if let Some(ms) = map.get("stall_next_get_file_ms").and_then(Value::as_u64) {
                f.stall_next_get_file = Some(Duration::from_millis(ms));
            }
            if let Some(ms) = map
                .get("stall_next_cdn_get_file_ms")
                .and_then(Value::as_u64)
            {
                f.stall_next_cdn_get_file = Some(Duration::from_millis(ms));
            }
            if let Some(fw) = map.get("next_flood_wait").and_then(Value::as_object) {
                let secs = fw.get("seconds").and_then(Value::as_u64).unwrap_or(1) as u32;
                let premium = fw.get("premium").and_then(Value::as_bool).unwrap_or(false);
                f.next_flood_wait = Some((secs, premium));
            }
        })
        .await;

    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

async fn apply_named_fault(
    fault_type: &str,
    map: &serde_json::Map<String, Value>,
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let remaining = match parse_positive_remaining(map.get("times")) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    let dc_id = map.get("dc_id").and_then(Value::as_i64).map(|n| n as i32);
    let file_id = match parse_optional_file_id(map.get("file_id")) {
        Ok(fid) => fid,
        Err(e) => return bad_request(e),
    };

    match fault_type {
        "flood_wait" | "flood_premium_wait" => {
            let rpc_name = map
                .get("rpc_name")
                .and_then(Value::as_str)
                .unwrap_or("upload.getFile")
                .to_string();
            let secs = map.get("seconds").and_then(Value::as_u64).unwrap_or(1);
            let msg = if fault_type == "flood_premium_wait" {
                format!("FLOOD_PREMIUM_WAIT_{secs}")
            } else {
                format!("FLOOD_WAIT_{secs}")
            };
            cluster
                .faults
                .update(|f| {
                    f.generic_rules.push(GenericFaultRule {
                        rpc_name,
                        dc_id,
                        file_id,
                        participant_filter: None,
                        action: GenericFaultAction::RpcError,
                        remaining,
                        code: 420,
                        message: msg,
                        stall_ms: 0,
                        then_rules: Vec::new(),
                    });
                })
                .await;
        }
        "stall" => {
            let rpc_name = map
                .get("rpc_name")
                .and_then(Value::as_str)
                .unwrap_or("upload.getFile")
                .to_string();
            let stall_ms = extract_stall_ms(map);
            cluster
                .faults
                .update(|f| {
                    f.generic_rules.push(GenericFaultRule {
                        rpc_name,
                        dc_id,
                        file_id,
                        participant_filter: None,
                        action: GenericFaultAction::Stall,
                        remaining,
                        code: 420,
                        message: String::new(),
                        stall_ms,
                        then_rules: Vec::new(),
                    });
                })
                .await;
        }
        "tcp_reset" => {
            let rpc_name = map
                .get("rpc_name")
                .and_then(Value::as_str)
                .unwrap_or("upload.getFile")
                .to_string();
            cluster
                .faults
                .update(|f| {
                    f.generic_rules.push(GenericFaultRule {
                        rpc_name,
                        dc_id,
                        file_id,
                        participant_filter: None,
                        action: GenericFaultAction::TcpReset,
                        remaining,
                        code: 0,
                        message: String::new(),
                        stall_ms: 0,
                        then_rules: Vec::new(),
                    });
                })
                .await;
        }
        "file_migrate" => {
            let target_dc = map.get("target_dc").and_then(Value::as_i64).unwrap_or(2) as i32;
            let rpc_name = map
                .get("rpc_name")
                .and_then(Value::as_str)
                .unwrap_or("upload.getFile")
                .to_string();
            cluster
                .faults
                .update(|f| {
                    f.generic_rules.push(GenericFaultRule {
                        rpc_name,
                        dc_id,
                        file_id,
                        participant_filter: None,
                        action: GenericFaultAction::RpcError,
                        remaining,
                        code: 303,
                        message: format!("FILE_MIGRATE_{target_dc}"),
                        stall_ms: 0,
                        then_rules: Vec::new(),
                    });
                })
                .await;
        }
        "file_reference_expired" => {
            let rpc_name = map
                .get("rpc_name")
                .and_then(Value::as_str)
                .unwrap_or("upload.getFile")
                .to_string();
            cluster
                .faults
                .update(|f| {
                    f.generic_rules.push(GenericFaultRule {
                        rpc_name,
                        dc_id,
                        file_id,
                        participant_filter: None,
                        action: GenericFaultAction::RpcError,
                        remaining,
                        code: 400,
                        message: "FILE_REFERENCE_EXPIRED".to_string(),
                        stall_ms: 0,
                        then_rules: Vec::new(),
                    });
                })
                .await;
        }
        "cdn_reupload_needed" => {
            let rpc_name = map
                .get("rpc_name")
                .and_then(Value::as_str)
                .unwrap_or("upload.getCdnFile")
                .to_string();
            cluster
                .faults
                .update(|f| {
                    f.generic_rules.push(GenericFaultRule {
                        rpc_name,
                        dc_id,
                        file_id,
                        participant_filter: None,
                        action: GenericFaultAction::CdnReuploadNeeded,
                        remaining,
                        code: 0,
                        message: String::new(),
                        stall_ms: 0,
                        then_rules: Vec::new(),
                    });
                })
                .await;
        }
        "takeout_init_delay" => {
            let secs = map.get("seconds").and_then(Value::as_u64).unwrap_or(1);
            cluster
                .faults
                .update(|f| {
                    f.generic_rules.push(GenericFaultRule {
                        rpc_name: "account.initTakeoutSession".to_string(),
                        dc_id,
                        file_id,
                        participant_filter: None,
                        action: GenericFaultAction::RpcError,
                        remaining,
                        code: 420,
                        message: format!("TAKEOUT_INIT_DELAY_{secs}"),
                        stall_ms: 0,
                        then_rules: Vec::new(),
                    });
                })
                .await;
        }
        "chat_admin_required" => {
            let pf = normalize_participant_filter(
                map.get("participant_filter")
                    .or_else(|| map.get("participant_filters"))
                    .or_else(|| map.get("filters")),
            )
            .unwrap_or_else(|| "admins,kicked,banned".to_string());
            cluster
                .faults
                .update(|f| {
                    f.generic_rules.push(GenericFaultRule {
                        rpc_name: "channels.getParticipants".to_string(),
                        dc_id,
                        file_id,
                        participant_filter: Some(pf),
                        action: GenericFaultAction::RpcError,
                        remaining,
                        code: 403,
                        message: "CHAT_ADMIN_REQUIRED".to_string(),
                        stall_ms: 0,
                        then_rules: Vec::new(),
                    });
                })
                .await;
        }
        "chat_forwards_restricted" => {
            cluster
                .faults
                .update(|f| {
                    f.chat_forwards_restricted = true;
                })
                .await;
        }
        "drop_author_forbidden" => {
            cluster
                .faults
                .update(|f| {
                    f.drop_author_forbidden = true;
                })
                .await;
        }
        "chat_write_forbidden" => {
            cluster
                .faults
                .update(|f| {
                    f.chat_write_forbidden = true;
                })
                .await;
        }
        "slowmode_wait" => {
            let secs = map.get("seconds").and_then(Value::as_u64).unwrap_or(1) as u32;
            cluster
                .faults
                .update(|f| {
                    f.next_slowmode_wait = Some(secs);
                })
                .await;
        }
        "tamper_cdn_offsets" => {
            if let Some(arr) = map.get("offsets").and_then(Value::as_array) {
                cluster
                    .faults
                    .update(|f| {
                        for item in arr {
                            if let Some(off) = item.as_i64() {
                                f.tamper_cdn_offsets.insert(off);
                            }
                        }
                    })
                    .await;
            }
        }
        other => return bad_request(format!("unknown fault type: {other}")),
    }

    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

fn parse_positive_remaining(val: Option<&Value>) -> Result<Option<usize>, String> {
    match val {
        None => Ok(Some(1)),
        Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                format!("invalid remaining value: expected positive integer or null, got {v}")
            })?;
            if n == 0 {
                return Err("invalid remaining value: must be >= 1 or null".to_string());
            }
            Ok(Some(n as usize))
        }
    }
}

fn parse_optional_file_id(val: Option<&Value>) -> Result<Option<i64>, String> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("invalid file_id: expected integer or null, got {v}")),
    }
}

fn parse_generic_rule(val: &Value) -> Result<GenericFaultRule, String> {
    let Some(map) = val.as_object() else {
        return Err("rule must be a JSON object".to_string());
    };
    let rpc_name = map
        .get("rpc_name")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing rpc_name".to_string())?
        .to_string();
    let action_str = map
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("rpc_error");
    let action = match action_str {
        "rpc_error" | "RpcError" => GenericFaultAction::RpcError,
        "tcp_reset" | "TcpReset" => GenericFaultAction::TcpReset,
        "stall" | "Stall" => GenericFaultAction::Stall,
        "cdn_reupload_needed" | "CdnReuploadNeeded" => GenericFaultAction::CdnReuploadNeeded,
        "pass" | "Pass" => GenericFaultAction::Pass,
        other => return Err(format!("unknown action: {other}")),
    };
    let dc_id = map.get("dc_id").and_then(Value::as_i64).map(|n| n as i32);
    let file_id = parse_optional_file_id(map.get("file_id"))?;
    let participant_filter = normalize_participant_filter(
        map.get("participant_filter")
            .or_else(|| map.get("participant_filters")),
    );
    let remaining = parse_positive_remaining(map.get("remaining"))?;
    let code = map
        .get("code")
        .or_else(|| map.get("error_code"))
        .and_then(Value::as_i64)
        .unwrap_or(420) as i32;
    let message = map
        .get("message")
        .or_else(|| map.get("error_message"))
        .and_then(Value::as_str)
        .unwrap_or(if action == GenericFaultAction::Pass {
            ""
        } else {
            "FLOOD_WAIT_1"
        })
        .to_string();
    let stall_ms = extract_stall_ms(map);
    let mut then_rules = Vec::new();
    if let Some(arr) = map.get("then_rules").and_then(Value::as_array) {
        for item in arr {
            then_rules.push(parse_generic_rule(item)?);
        }
    }
    Ok(GenericFaultRule {
        rpc_name,
        dc_id,
        file_id,
        participant_filter,
        action,
        remaining,
        code,
        message,
        stall_ms,
        then_rules,
    })
}

fn extract_stall_ms(map: &serde_json::Map<String, Value>) -> u64 {
    if let Some(ms) = map.get("stall_ms").and_then(Value::as_u64) {
        return ms;
    }
    if let Some(secs) = map.get("stall_seconds").and_then(Value::as_f64) {
        return (secs.max(0.0) * 1000.0).round() as u64;
    }
    0
}

fn normalize_participant_filter_str(s: &str) -> String {
    if let Some(hex_str) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))
        && let Ok(cid) = u32::from_str_radix(hex_str, 16)
        && let Some(name) = map_filter_cid(cid)
    {
        return name.to_string();
    }
    if let Ok(cid) = s.parse::<u32>()
        && let Some(name) = map_filter_cid(cid)
    {
        return name.to_string();
    }
    s.to_string()
}

fn normalize_participant_filter(val: Option<&Value>) -> Option<String> {
    let v = val?;
    match v {
        Value::Null => None,
        Value::String(s) => {
            let parts: Vec<String> = s
                .split(',')
                .map(|part| normalize_participant_filter_str(part.trim()))
                .filter(|part| !part.is_empty())
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(","))
            }
        }
        Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|item| {
                    if let Some(s) = item.as_str() {
                        Some(normalize_participant_filter_str(s.trim()))
                    } else if let Some(cid) = item.as_u64() {
                        map_filter_cid(cid as u32).map(ToString::to_string)
                    } else {
                        None
                    }
                })
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(","))
            }
        }
        Value::Number(n) => n
            .as_u64()
            .and_then(|cid| map_filter_cid(cid as u32))
            .map(ToString::to_string),
        _ => None,
    }
}

fn map_filter_cid(cid: u32) -> Option<&'static str> {
    if cid == tl::types::ChannelParticipantsAdmins::CONSTRUCTOR_ID {
        Some("admins")
    } else if cid == tl::types::ChannelParticipantsKicked::CONSTRUCTOR_ID {
        Some("kicked")
    } else if cid == tl::types::ChannelParticipantsBanned::CONSTRUCTOR_ID {
        Some("banned")
    } else if cid == tl::types::ChannelParticipantsBots::CONSTRUCTOR_ID {
        Some("bots")
    } else if cid == tl::types::ChannelParticipantsSearch::CONSTRUCTOR_ID || cid == 0x0656_ac47 {
        // Canonical TL CID in grammers-tl-types is 0x0656ac4b; 0x0656ac47 is accepted as a compatibility alias.
        Some("search")
    } else if cid == tl::types::ChannelParticipantsContacts::CONSTRUCTOR_ID {
        Some("contacts")
    } else if cid == tl::types::ChannelParticipantsMentions::CONSTRUCTOR_ID {
        Some("mentions")
    } else if cid == tl::types::ChannelParticipantsRecent::CONSTRUCTOR_ID {
        Some("recent")
    } else {
        None
    }
}

#[derive(Debug, Default, Deserialize)]
struct ClearFaultsRequest {
    clear_history: Option<bool>,
}

async fn handle_faults_clear(bytes: &[u8], cluster: &MockTelegramCluster) -> Response<Full<Bytes>> {
    let req: ClearFaultsRequest = match parse_optional_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    cluster
        .faults
        .clear_rules(req.clear_history.unwrap_or(false))
        .await;
    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

#[derive(Debug, Default, Deserialize)]
struct ClearSentRequest {
    kind: Option<String>,
}

async fn handle_sent_clear(bytes: &[u8], cluster: &MockTelegramCluster) -> Response<Full<Bytes>> {
    let req: ClearSentRequest = match parse_optional_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    match req.kind.as_deref().unwrap_or("all") {
        "all" => cluster.clear_sent_records_kind(true, true).await,
        "sent" | "sent_media" => cluster.clear_sent_records_kind(true, false).await,
        "forwarded" => cluster.clear_sent_records_kind(false, true).await,
        other => return bad_request(format!("unknown sent clear kind: {other}")),
    }
    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

fn snapshot_to_json(snap: MockClusterStateSnapshot) -> Value {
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
        "has_audio_meta": rec.has_audio_meta,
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

fn decode_fixed_bytes<const N: usize>(b64: &str, field: &str) -> Result<[u8; N], String> {
    let raw = STANDARD
        .decode(b64)
        .map_err(|e| format!("invalid {field}: {e}"))?;
    let arr: [u8; N] = raw
        .try_into()
        .map_err(|v: Vec<u8>| format!("{field} must be {N} bytes, got {}", v.len()))?;
    Ok(arr)
}

fn json_resp(status: StatusCode, val: &Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(val.to_string())))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

fn bad_request(msg: String) -> Response<Full<Bytes>> {
    json_resp(StatusCode::BAD_REQUEST, &json!({ "error": msg }))
}

fn not_found() -> Response<Full<Bytes>> {
    json_resp(StatusCode::NOT_FOUND, &json!({ "error": "not found" }))
}

fn method_not_allowed() -> Response<Full<Bytes>> {
    json_resp(
        StatusCode::METHOD_NOT_ALLOWED,
        &json!({ "error": "method not allowed" }),
    )
}
