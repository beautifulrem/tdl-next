use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes::cipher::{KeyIvInit, StreamCipher};
use flate2::read::GzDecoder;
use grammers_crypto::AuthKey;
use grammers_tl_types::{self as tl, Cursor, Deserializable, Identifiable, Serializable};
use hmac::Hmac;
use num_bigint::BigUint;
use sha2::{Digest as _, Sha256, Sha512};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;

use tdl_protocol::{FileHashEntry, FileLocation, MediaSummary, OriginRef, PeerRefData, TdlSession};

use crate::crypto_server::{
    FullServerTransport, PlainDhState, TEST_DH_PRIME, TestRsaKeypair, decode_plain_packet,
    encode_plain_packet, encode_rpc_error, encode_rpc_result, next_server_msg_id,
    server_decrypt_v2, server_encrypt_v2,
};

type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;

/// Action taken when a [`GenericFaultRule`] matches an incoming RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenericFaultAction {
    #[serde(alias = "RpcError")]
    RpcError,
    #[serde(alias = "TcpReset")]
    TcpReset,
    #[serde(alias = "Stall")]
    Stall,
    #[serde(alias = "CdnReuploadNeeded")]
    CdnReuploadNeeded,
    #[serde(alias = "Pass")]
    Pass,
}

impl GenericFaultAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RpcError => "rpc_error",
            Self::TcpReset => "tcp_reset",
            Self::Stall => "stall",
            Self::CdnReuploadNeeded => "cdn_reupload_needed",
            Self::Pass => "pass",
        }
    }
}

fn default_generic_remaining() -> Option<usize> {
    Some(1)
}

fn default_generic_code() -> i32 {
    420
}

fn default_generic_message() -> String {
    "FLOOD_WAIT_1".to_string()
}

/// Generic FIFO fault rule matching an RPC by name, optional DC ID, optional file ID, and optional participant filter.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GenericFaultRule {
    pub rpc_name: String,
    #[serde(default)]
    pub dc_id: Option<i32>,
    #[serde(default)]
    pub file_id: Option<i64>,
    #[serde(default)]
    pub participant_filter: Option<String>,
    pub action: GenericFaultAction,
    #[serde(default = "default_generic_remaining")]
    pub remaining: Option<usize>,
    #[serde(default = "default_generic_code")]
    pub code: i32,
    #[serde(default = "default_generic_message")]
    pub message: String,
    #[serde(default)]
    pub stall_ms: u64,
    #[serde(default)]
    pub then_rules: Vec<GenericFaultRule>,
}

/// Fault-injection rules applied by `MockTelegramCluster` / `MockDcServer`.
#[derive(Debug, Clone, Default)]
pub struct FaultRule {
    pub chunk_delay: Option<Duration>,
    pub upload_delay: Option<Duration>,
    pub migrate_file_to_dc: HashMap<i64, i32>,
    pub expired_file_refs: HashSet<Vec<u8>>,
    pub expired_peer_photos: HashSet<i64>,
    pub next_flood_wait: Option<(u32, bool)>,
    pub next_forward_flood_waits: Vec<(u32, bool)>,
    pub next_send_media_flood_waits: Vec<(u32, bool)>,
    pub constructor_flood_waits: HashMap<u32, Vec<(u32, bool)>>,
    pub next_takeout_init_delay: Option<u32>,
    pub next_slowmode_wait: Option<u32>,
    pub drop_tcp_after_get_file_requests: Option<usize>,
    pub drop_tcp_after_save_part_requests: Option<usize>,
    pub stall_next_get_file: Option<Duration>,
    pub stall_next_cdn_get_file: Option<Duration>,
    pub non_static_dc_options: bool,
    pub chat_forwards_restricted: bool,
    pub drop_author_forbidden: bool,
    pub chat_write_forbidden: bool,
    pub chat_write_forbidden_peers: HashSet<i64>,
    pub chat_admin_required_filters: HashSet<String>,
    pub cdn_redirect_files: HashSet<i64>,
    pub require_reupload_once: bool,
    pub evict_cdn_auth_key_once: bool,
    pub tamper_cdn_offsets: HashSet<i64>,
    pub truncate_cdn_offsets: HashMap<i64, usize>,
    pub omit_cdn_hashes: bool,
    pub partial_cdn_hashes_max_blocks: Option<usize>,
    pub omit_cdn_hashes_from_offset: Option<i64>,
    pub custom_cdn_hashes: Option<Vec<FileHashEntry>>,
    pub generic_rules: Vec<GenericFaultRule>,
    pub triggered_history: Vec<String>,
}

/// Thread-safe handle to mutate fault-injection rules at runtime.
#[derive(Debug, Clone, Default)]
pub struct FaultScript {
    inner: Arc<Mutex<FaultRule>>,
}

impl FaultScript {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn update(&self, f: impl FnOnce(&mut FaultRule)) {
        let mut guard = self.inner.lock().await;
        f(&mut guard);
    }

    pub async fn snapshot(&self) -> FaultRule {
        self.inner.lock().await.clone()
    }

    /// Clears all active fault rules while preserving `triggered_history` unless `clear_history` is true.
    pub async fn clear_rules(&self, clear_history: bool) {
        let mut guard = self.inner.lock().await;
        let preserved_history = if clear_history {
            Vec::new()
        } else {
            std::mem::take(&mut guard.triggered_history)
        };
        *guard = FaultRule {
            triggered_history: preserved_history,
            ..FaultRule::default()
        };
    }
}

/// Global chronologically ordered audit record for every dispatched RPC across all DCs.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MockAuditEntry {
    pub seq: u64,
    pub dc_id: i32,
    pub port: u16,
    pub is_media_only: bool,
    pub auth_key_id: i64,
    pub session_id: i64,
    pub rpc_name: String,
    pub takeout_id: Option<i64>,
    pub layer: i32,
    pub without_updates: bool,
}

/// Recorded RPC invocation seen by a mock DC socket.
#[derive(Debug, Clone)]
pub struct MockRequestRecord {
    pub dc_id: i32,
    pub is_media_only: bool,
    pub session_id: i64,
    pub constructor_id: u32,
    pub takeout_id: Option<i64>,
}

/// Point-in-time TCP & session metrics observed on a single mock DC endpoint.
#[derive(Debug, Clone, Default)]
pub struct TcpMetricsSnapshot {
    pub dc_id: i32,
    pub is_media_only: bool,
    pub active_connections: usize,
    pub max_concurrent_connections: usize,
    pub total_connections: usize,
    pub max_concurrent_uploads: usize,
    pub distinct_session_ids: HashSet<i64>,
    pub request_log: Vec<MockRequestRecord>,
    pub get_file_offsets: Vec<i64>,
    pub get_cdn_file_hashes_offsets: Vec<i64>,
}

#[derive(Debug)]
struct DcMetricsInner {
    dc_id: i32,
    is_media_only: bool,
    active_connections: AtomicUsize,
    max_concurrent_connections: AtomicUsize,
    total_connections: AtomicUsize,
    in_flight_uploads: AtomicUsize,
    max_concurrent_uploads: AtomicUsize,
    distinct_session_ids: Mutex<HashSet<i64>>,
    request_log: Mutex<Vec<MockRequestRecord>>,
    get_file_offsets: Mutex<Vec<i64>>,
    get_cdn_file_hashes_offsets: Mutex<Vec<i64>>,
}

impl DcMetricsInner {
    fn new(dc_id: i32, is_media_only: bool) -> Self {
        Self {
            dc_id,
            is_media_only,
            active_connections: AtomicUsize::new(0),
            max_concurrent_connections: AtomicUsize::new(0),
            total_connections: AtomicUsize::new(0),
            in_flight_uploads: AtomicUsize::new(0),
            max_concurrent_uploads: AtomicUsize::new(0),
            distinct_session_ids: Mutex::new(HashSet::new()),
            request_log: Mutex::new(Vec::new()),
            get_file_offsets: Mutex::new(Vec::new()),
            get_cdn_file_hashes_offsets: Mutex::new(Vec::new()),
        }
    }

    fn on_connect(&self) {
        self.total_connections.fetch_add(1, Ordering::Relaxed);
        let active = self.active_connections.fetch_add(1, Ordering::AcqRel) + 1;
        update_max(&self.max_concurrent_connections, active);
    }

    fn on_disconnect(&self) {
        self.active_connections.fetch_sub(1, Ordering::AcqRel);
    }

    async fn snapshot(&self) -> TcpMetricsSnapshot {
        TcpMetricsSnapshot {
            dc_id: self.dc_id,
            is_media_only: self.is_media_only,
            active_connections: self.active_connections.load(Ordering::Acquire),
            max_concurrent_connections: self.max_concurrent_connections.load(Ordering::Acquire),
            total_connections: self.total_connections.load(Ordering::Acquire),
            max_concurrent_uploads: self.max_concurrent_uploads.load(Ordering::Acquire),
            distinct_session_ids: self.distinct_session_ids.lock().await.clone(),
            request_log: self.request_log.lock().await.clone(),
            get_file_offsets: self.get_file_offsets.lock().await.clone(),
            get_cdn_file_hashes_offsets: self.get_cdn_file_hashes_offsets.lock().await.clone(),
        }
    }
}

fn update_max(target: &AtomicUsize, val: usize) {
    let mut cur = target.load(Ordering::Acquire);
    while val > cur {
        match target.compare_exchange_weak(cur, val, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(next) => cur = next,
        }
    }
}

#[derive(Debug, Clone)]
struct CdnMockFile {
    file_id: i64,
    encryption_key: [u8; 32],
    encryption_iv: [u8; 16],
    reupload_token: Vec<u8>,
    corrupt_hash: bool,
}

#[derive(Debug, Clone)]
struct MockFileMeta {
    dc_id: Option<i32>,
    cdn_enabled: bool,
    cdn_corrupt_hash: bool,
    file_ref: Option<Vec<u8>>,
    refreshed_ref: Option<Vec<u8>>,
    ref_expired: bool,
    rejected_expired_once: bool,
}

/// Options for [`MockTelegramCluster::seed_file_with_options`].
#[derive(Debug, Clone, Default)]
pub struct MockFileSeedOptions {
    pub dc_id: Option<i32>,
    pub cdn_enabled: bool,
    pub cdn_corrupt_hash: bool,
    pub cdn_key: Option<[u8; 32]>,
    pub cdn_iv: Option<[u8; 16]>,
    pub file_token: Option<Vec<u8>>,
    pub reupload_token: Option<Vec<u8>>,
    pub file_ref: Option<Vec<u8>>,
    pub refreshed_ref: Option<Vec<u8>>,
    pub ref_expired: bool,
}

#[derive(Debug, Clone)]
pub struct MockUserSpec {
    pub id: i64,
    pub access_hash: i64,
    pub username: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub phone: Option<String>,
    pub photo_id: Option<(i64, i32)>,
}

#[derive(Debug, Clone)]
pub struct MockChatSpec {
    pub id: i64,
    pub title: String,
    pub noforwards: bool,
    pub photo_id: Option<(i64, i32)>,
}

#[derive(Debug, Clone)]
pub struct MockChannelSpec {
    pub id: i64,
    pub access_hash: i64,
    pub title: String,
    pub username: Option<String>,
    pub broadcast: bool,
    pub megagroup: bool,
    pub forum: bool,
    pub noforwards: bool,
    pub photo_id: Option<(i64, i32)>,
}

/// Parsed Telegram `MessageEntity` metadata captured in [`MockSentRecord`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MockSentEntity {
    pub kind: String,
    pub offset: i32,
    pub length: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collapsed: Option<bool>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct MockSentRecord {
    pub constructor_id: u32,
    pub rpc_name: String,
    pub msg_id: Option<i32>,
    pub msg_ids: Vec<i32>,
    pub from_peer_kind: Option<String>,
    pub from_peer_id: Option<i64>,
    pub to_peer_kind: Option<String>,
    pub to_peer_id: Option<i64>,
    pub reply_to_msg_id: Option<i32>,
    pub reply_to_top_id: Option<i32>,
    pub has_reply_to: bool,
    pub silent: bool,
    pub drop_author: bool,
    pub drop_media_captions: bool,
    pub message: Option<String>,
    pub media_kind: String,
    pub has_entities: bool,
    pub entities: Vec<MockSentEntity>,
    pub has_thumb: bool,
    pub nosound_video: bool,
    pub force_file: bool,
    pub has_video_meta: bool,
    pub has_audio_meta: bool,
    pub existing_media: bool,
    pub forwarded_msg_ids: Vec<i32>,
    pub album_captions: Vec<String>,
    pub album_media_kinds: Vec<String>,
    pub album_has_entities: Vec<bool>,
    pub album_entities: Vec<Vec<MockSentEntity>>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct MockForumTopicSpec {
    pub id: i32,
    pub title: String,
    pub top_message: i32,
    pub date: i32,
    pub closed: bool,
    pub pinned: bool,
    pub hidden: bool,
}

#[derive(Debug, Clone)]
pub struct MockMessageExtras {
    pub date: Option<i32>,
    pub from_id: Option<i64>,
    pub reply_to_msg_id: Option<i32>,
    pub reply_to_top_id: Option<i32>,
    pub forum_topic: bool,
    pub noforwards: bool,
    pub service: bool,
    pub has_media: bool,
    pub is_photo: bool,
    pub mime_type: Option<String>,
    pub views: Option<i32>,
    pub forwards: Option<i32>,
}

impl Default for MockMessageExtras {
    fn default() -> Self {
        Self {
            date: None,
            from_id: None,
            reply_to_msg_id: None,
            reply_to_top_id: None,
            forum_topic: false,
            noforwards: false,
            service: false,
            has_media: true,
            is_photo: false,
            mime_type: None,
            views: None,
            forwards: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MockMessageSpec {
    pub id: i32,
    pub peer_id: i64,
    pub grouped_id: Option<i64>,
    pub text: String,
    pub file_id: i64,
    pub file_name: String,
    pub dc_id: i32,
    pub file_ref: Vec<u8>,
}

/// Synthetic auth / 2FA / QR / logout configuration for [`MockTelegramCluster`].
#[derive(Debug, Clone)]
pub struct MockAuthConfig {
    pub expected_phone_code: String,
    pub phone_migrate_dc: Option<i32>,
    pub require_2fa: bool,
    pub srp_password: Option<Vec<u8>>,
    pub srp_hint: Option<String>,
    pub srp_salt1: Vec<u8>,
    pub srp_salt2: Vec<u8>,
    pub srp_b_secret: Vec<u8>,
    pub srp_id: i64,
    pub qr_polls_before_success: usize,
    pub qr_migrate_dc: Option<i32>,
    pub qr_requires_2fa: bool,
    pub enforce_auth_for_self: bool,
    pub user_id: i64,
    pub username: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub phone: Option<String>,
}

impl Default for MockAuthConfig {
    fn default() -> Self {
        Self {
            expected_phone_code: "12345".to_string(),
            phone_migrate_dc: None,
            require_2fa: false,
            srp_password: None,
            srp_hint: Some("mock-hint".to_string()),
            srp_salt1: (0u8..40)
                .map(|i| i.wrapping_mul(7).wrapping_add(3))
                .collect(),
            srp_salt2: (0u8..16)
                .map(|i| i.wrapping_mul(11).wrapping_add(5))
                .collect(),
            srp_b_secret: (0u8..=255)
                .map(|i| i.wrapping_mul(19).wrapping_add(1))
                .collect(),
            srp_id: 987_654_321,
            qr_polls_before_success: 0,
            qr_migrate_dc: None,
            qr_requires_2fa: false,
            enforce_auth_for_self: false,
            user_id: 42_001,
            username: Some("mock_user".to_string()),
            first_name: Some("Mock".to_string()),
            last_name: Some("User".to_string()),
            phone: Some("10000000001".to_string()),
        }
    }
}

/// Snapshot of a seeded channel for external inspection (`/v1/state`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct MockChannelStateDto {
    pub id: i64,
    pub access_hash: i64,
    pub title: String,
    pub username: Option<String>,
    pub broadcast: bool,
    pub megagroup: bool,
    pub forum: bool,
    pub noforwards: bool,
    pub unjoined: bool,
    pub linked_chat_id: Option<i64>,
    pub topics: Vec<MockForumTopicSpec>,
}

/// Snapshot of the self user identity for external inspection (`/v1/state`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct MockSelfUserDto {
    pub id: i64,
    pub access_hash: i64,
    pub username: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub phone: Option<String>,
}

/// Complete point-in-time snapshot of [`MockTelegramCluster`] state for `/v1/state`.
#[derive(Debug, Clone)]
pub struct MockClusterStateSnapshot {
    pub dc_ports: HashMap<String, u16>,
    pub audit_log: Vec<MockAuditEntry>,
    pub sent_records: Vec<MockSentRecord>,
    pub uploaded_parts: HashMap<i64, HashMap<i32, Vec<u8>>>,
    pub uploaded_big_flags: HashMap<i64, bool>,
    pub active_takeouts: Vec<i64>,
    pub triggered_history: Vec<String>,
    pub authorized_key_ids: Vec<i64>,
    pub auth_keys: BTreeMap<i64, Vec<u8>>,
    pub channels: BTreeMap<i64, MockChannelStateDto>,
    pub self_user: MockSelfUserDto,
}

struct MockClusterShared {
    dc1_addr: SocketAddr,
    dc1_media_addr: SocketAddr,
    dc2_addr: SocketAddr,
    dc2_media_addr: SocketAddr,
    dc4_addr: SocketAddr,
    dc4_media_addr: SocketAddr,
    cdn203_addr: SocketAddr,
    dc_auth_keys: HashMap<i32, AuthKey>,
    dc_rsa_key: TestRsaKeypair,
    dynamic_dc_auth_keys: RwLock<HashMap<(i32, i64), AuthKey>>,
    global_auth_keys: RwLock<HashMap<i64, AuthKey>>,
    cdn_rsa_key: TestRsaKeypair,
    cdn_session_keys: RwLock<HashMap<i64, AuthKey>>,
    files: RwLock<HashMap<i64, Vec<u8>>>,
    per_file_meta: RwLock<HashMap<i64, MockFileMeta>>,
    peer_photos: RwLock<HashMap<i64, Vec<u8>>>,
    cdn_tokens: RwLock<HashMap<Vec<u8>, CdnMockFile>>,
    messages: RwLock<HashMap<(i64, i32), MockMessageSpec>>,
    message_extras: RwLock<HashMap<(i64, i32), MockMessageExtras>>,
    users: RwLock<HashMap<i64, MockUserSpec>>,
    bot_user_ids: RwLock<HashSet<i64>>,
    user_is_self_ids: RwLock<HashSet<i64>>,
    chats: RwLock<HashMap<i64, MockChatSpec>>,
    channels: RwLock<HashMap<i64, MockChannelSpec>>,
    unjoined_channels: RwLock<HashSet<i64>>,
    forbidden_channels: RwLock<HashMap<i64, String>>,
    channel_linked_chats: RwLock<HashMap<i64, i64>>,
    forum_topics: RwLock<HashMap<i64, Vec<MockForumTopicSpec>>>,
    channel_participants: RwLock<HashMap<(i64, String), Vec<i64>>>,
    chat_participants: RwLock<HashMap<i64, Vec<i64>>>,
    blocked_peers: RwLock<Vec<(i32, i64)>>,
    sent_records: Mutex<Vec<MockSentRecord>>,
    uploaded_parts: Mutex<HashMap<i64, HashMap<i32, Vec<u8>>>>,
    uploaded_big_flags: Mutex<HashMap<i64, bool>>,
    exported_auths: Mutex<HashMap<i64, Vec<u8>>>,
    fresh_file_ref: RwLock<Vec<u8>>,
    faults: FaultScript,
    auth_cfg: RwLock<MockAuthConfig>,
    authorized_key_ids: RwLock<HashSet<i64>>,
    qr_poll_counts: AtomicUsize,
    takeout_counter: AtomicI64,
    active_takeouts: RwLock<HashSet<i64>>,
    active_takeout_owners: RwLock<HashMap<i64, i64>>,
    next_sent_msg_id: AtomicI64,
    audit_seq: AtomicU64,
    audit_log: Mutex<Vec<MockAuditEntry>>,
}

/// Handle to one mock DC listener inside [`MockTelegramCluster`].
#[derive(Debug)]
pub struct MockDcHandle {
    pub dc_id: i32,
    pub is_media_only: bool,
    pub is_cdn: bool,
    pub addr: SocketAddr,
    metrics: Arc<DcMetricsInner>,
    task: JoinHandle<()>,
}

impl MockDcHandle {
    pub async fn metrics(&self) -> TcpMetricsSnapshot {
        self.metrics.snapshot().await
    }
}

impl Drop for MockDcHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Complete offline multi-DC synthetic MTProto TCP cluster (DC1 + Media DC1 + DC2 + Media DC2 + DC4 + Media DC4 + CDN DC203).
pub struct MockTelegramCluster {
    pub dc1_primary: MockDcHandle,
    pub dc1_media: MockDcHandle,
    pub dc2_primary: MockDcHandle,
    pub dc2_media: MockDcHandle,
    pub dc4_primary: MockDcHandle,
    pub dc4_media: MockDcHandle,
    pub dc203_cdn: MockDcHandle,
    pub faults: FaultScript,
    shared: Arc<MockClusterShared>,
    dc1_key_bytes: [u8; 256],
    dc2_key_bytes: [u8; 256],
    dc4_key_bytes: [u8; 256],
}

impl std::fmt::Debug for MockTelegramCluster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockTelegramCluster")
            .field("dc1_primary", &self.dc1_primary.addr)
            .field("dc1_media", &self.dc1_media.addr)
            .field("dc2_primary", &self.dc2_primary.addr)
            .field("dc2_media", &self.dc2_media.addr)
            .field("dc4_primary", &self.dc4_primary.addr)
            .field("dc4_media", &self.dc4_media.addr)
            .field("dc203_cdn", &self.dc203_cdn.addr)
            .finish()
    }
}

impl MockTelegramCluster {
    /// Starts all 7 loopback TCP mock DC servers (DC1, DC1-media, DC2, DC2-media, DC4, DC4-media, CDN DC203).
    pub async fn start() -> Self {
        let l1_p = TcpListener::bind("127.0.0.1:0").await.expect("bind dc1");
        let l1_m = TcpListener::bind("127.0.0.1:0").await.expect("bind dc1m");
        let l2_p = TcpListener::bind("127.0.0.1:0").await.expect("bind dc2");
        let l2_m = TcpListener::bind("127.0.0.1:0").await.expect("bind dc2m");
        let l4_p = TcpListener::bind("127.0.0.1:0").await.expect("bind dc4");
        let l4_m = TcpListener::bind("127.0.0.1:0").await.expect("bind dc4m");
        let l_cdn = TcpListener::bind("127.0.0.1:0").await.expect("bind cdn203");

        let dc1_addr = l1_p.local_addr().expect("dc1 addr");
        let dc1_media_addr = l1_m.local_addr().expect("dc1m addr");
        let dc2_addr = l2_p.local_addr().expect("dc2 addr");
        let dc2_media_addr = l2_m.local_addr().expect("dc2m addr");
        let dc4_addr = l4_p.local_addr().expect("dc4 addr");
        let dc4_media_addr = l4_m.local_addr().expect("dc4m addr");
        let cdn203_addr = l_cdn.local_addr().expect("cdn addr");

        let mut dc1_key_bytes = [0u8; 256];
        let mut dc2_key_bytes = [0u8; 256];
        let mut dc4_key_bytes = [0u8; 256];
        for (i, b) in dc1_key_bytes.iter_mut().enumerate() {
            *b = ((i * 13 + 7) & 0xff) as u8;
        }
        for (i, b) in dc2_key_bytes.iter_mut().enumerate() {
            *b = ((i * 29 + 3) & 0xff) as u8;
        }
        for (i, b) in dc4_key_bytes.iter_mut().enumerate() {
            *b = ((i * 43 + 11) & 0xff) as u8;
        }
        let mut dc_auth_keys = HashMap::new();
        let ak1 = AuthKey::from_bytes(dc1_key_bytes);
        let ak2 = AuthKey::from_bytes(dc2_key_bytes);
        let ak4 = AuthKey::from_bytes(dc4_key_bytes);
        let mut initial_authorized = HashSet::new();
        initial_authorized.insert(i64::from_le_bytes(ak1.key_id()));
        initial_authorized.insert(i64::from_le_bytes(ak2.key_id()));
        initial_authorized.insert(i64::from_le_bytes(ak4.key_id()));
        dc_auth_keys.insert(1, ak1);
        dc_auth_keys.insert(2, ak2);
        dc_auth_keys.insert(4, ak4);

        let faults = FaultScript::new();
        let shared = Arc::new(MockClusterShared {
            dc1_addr,
            dc1_media_addr,
            dc2_addr,
            dc2_media_addr,
            dc4_addr,
            dc4_media_addr,
            cdn203_addr,
            dc_auth_keys,
            dc_rsa_key: TestRsaKeypair::deterministic_dc_test_keypair(),
            dynamic_dc_auth_keys: RwLock::new(HashMap::new()),
            global_auth_keys: RwLock::new(HashMap::new()),
            cdn_rsa_key: TestRsaKeypair::deterministic_test_keypair(),
            cdn_session_keys: RwLock::new(HashMap::new()),
            files: RwLock::new(HashMap::new()),
            per_file_meta: RwLock::new(HashMap::new()),
            peer_photos: RwLock::new(HashMap::new()),
            cdn_tokens: RwLock::new(HashMap::new()),
            messages: RwLock::new(HashMap::new()),
            message_extras: RwLock::new(HashMap::new()),
            users: RwLock::new(HashMap::new()),
            bot_user_ids: RwLock::new(HashSet::new()),
            user_is_self_ids: RwLock::new(HashSet::new()),
            chats: RwLock::new(HashMap::new()),
            channels: RwLock::new(HashMap::new()),
            unjoined_channels: RwLock::new(HashSet::new()),
            forbidden_channels: RwLock::new(HashMap::new()),
            channel_linked_chats: RwLock::new(HashMap::new()),
            forum_topics: RwLock::new(HashMap::new()),
            channel_participants: RwLock::new(HashMap::new()),
            chat_participants: RwLock::new(HashMap::new()),
            blocked_peers: RwLock::new(Vec::new()),
            sent_records: Mutex::new(Vec::new()),
            uploaded_parts: Mutex::new(HashMap::new()),
            uploaded_big_flags: Mutex::new(HashMap::new()),
            exported_auths: Mutex::new(HashMap::new()),
            fresh_file_ref: RwLock::new(vec![0xaa, 0xbb, 0xcc, 0xdd]),
            faults: faults.clone(),
            auth_cfg: RwLock::new(MockAuthConfig::default()),
            authorized_key_ids: RwLock::new(initial_authorized),
            qr_poll_counts: AtomicUsize::new(0),
            takeout_counter: AtomicI64::new(9000),
            active_takeouts: RwLock::new(HashSet::new()),
            active_takeout_owners: RwLock::new(HashMap::new()),
            next_sent_msg_id: AtomicI64::new(5000),
            audit_seq: AtomicU64::new(1),
            audit_log: Mutex::new(Vec::new()),
        });

        let dc1_primary = spawn_dc(l1_p, 1, false, false, Arc::clone(&shared));
        let dc1_media = spawn_dc(l1_m, 1, true, false, Arc::clone(&shared));
        let dc2_primary = spawn_dc(l2_p, 2, false, false, Arc::clone(&shared));
        let dc2_media = spawn_dc(l2_m, 2, true, false, Arc::clone(&shared));
        let dc4_primary = spawn_dc(l4_p, 4, false, false, Arc::clone(&shared));
        let dc4_media = spawn_dc(l4_m, 4, true, false, Arc::clone(&shared));
        let dc203_cdn = spawn_dc(l_cdn, 203, false, true, Arc::clone(&shared));

        Self {
            dc1_primary,
            dc1_media,
            dc2_primary,
            dc2_media,
            dc4_primary,
            dc4_media,
            dc203_cdn,
            faults,
            shared,
            dc1_key_bytes,
            dc2_key_bytes,
            dc4_key_bytes,
        }
    }

    /// Returns a map of DC role labels (`"1"`, `"1_media"`, `"2"`, `"2_media"`, `"4"`, `"4_media"`, `"203"`) to TCP ports.
    pub fn dc_ports(&self) -> HashMap<String, u16> {
        let mut map = HashMap::new();
        map.insert("1".to_string(), self.dc1_primary.addr.port());
        map.insert("1_media".to_string(), self.dc1_media.addr.port());
        map.insert("2".to_string(), self.dc2_primary.addr.port());
        map.insert("2_media".to_string(), self.dc2_media.addr.port());
        map.insert("4".to_string(), self.dc4_primary.addr.port());
        map.insert("4_media".to_string(), self.dc4_media.addr.port());
        map.insert("203".to_string(), self.dc203_cdn.addr.port());
        map
    }

    /// Returns the PEM-encoded test RSA public key for primary/media DCs.
    pub fn dc_public_key_pem(&self) -> &str {
        &self.shared.dc_rsa_key.pkcs1_pem
    }

    /// Returns the PEM-encoded test RSA public key for CDN DC 203.
    pub fn cdn_public_key_pem(&self) -> &str {
        &self.shared.cdn_rsa_key.pkcs1_pem
    }

    /// Creates an unauthenticated [`TdlSession`] seeded only with DC 1 primary endpoint (`auth_key: None`)
    /// so real RSA+DH pre-auth and `help.getConfig` discovery run end-to-end.
    pub fn build_unauthed_client_session(&self) -> Arc<TdlSession> {
        let session = TdlSession::new(1);
        session.clear_unauthed_default_endpoints();
        session.set_dc_endpoint(1, self.dc1_primary.addr, None, false, false);
        Arc::new(session)
    }

    /// Seeds a mock user (used for `users.getUsers` / `OriginRef::UserProfile`).
    pub async fn seed_user(&self, spec: MockUserSpec) {
        self.shared.users.write().await.insert(spec.id, spec);
    }

    /// Seeds a mock user with optional `is_bot` and `is_self` flags without altering [`MockUserSpec`].
    pub async fn seed_user_with_flags(&self, spec: MockUserSpec, is_bot: bool, is_self: bool) {
        let id = spec.id;
        self.shared.users.write().await.insert(id, spec);
        {
            let mut bots = self.shared.bot_user_ids.write().await;
            if is_bot {
                bots.insert(id);
            } else {
                bots.remove(&id);
            }
        }
        {
            let mut self_ids = self.shared.user_is_self_ids.write().await;
            if is_self {
                self_ids.insert(id);
            } else {
                self_ids.remove(&id);
            }
        }
    }

    /// Upserts a participant user from partial fields without clobbering existing metadata when omitted.
    #[allow(clippy::too_many_arguments)]
    pub async fn upsert_participant_user(
        &self,
        id: i64,
        access_hash: Option<i64>,
        username: Option<String>,
        first_name: Option<String>,
        last_name: Option<String>,
        phone: Option<String>,
        photo_id: Option<(i64, i32)>,
        is_bot: Option<bool>,
        is_self: Option<bool>,
    ) {
        {
            let mut users = self.shared.users.write().await;
            match users.get_mut(&id) {
                Some(existing) => {
                    if let Some(ah) = access_hash {
                        existing.access_hash = ah;
                    }
                    if username.is_some() {
                        existing.username = username;
                    }
                    if first_name.is_some() {
                        existing.first_name = first_name;
                    }
                    if last_name.is_some() {
                        existing.last_name = last_name;
                    }
                    if phone.is_some() {
                        existing.phone = phone;
                    }
                    if photo_id.is_some() {
                        existing.photo_id = photo_id;
                    }
                }
                None => {
                    users.insert(
                        id,
                        MockUserSpec {
                            id,
                            access_hash: access_hash.unwrap_or_else(|| id.saturating_mul(111)),
                            username,
                            first_name,
                            last_name,
                            phone,
                            photo_id,
                        },
                    );
                }
            }
        }
        if let Some(bot_flag) = is_bot {
            let mut bots = self.shared.bot_user_ids.write().await;
            if bot_flag {
                bots.insert(id);
            } else {
                bots.remove(&id);
            }
        }
        if let Some(self_flag) = is_self {
            let mut self_ids = self.shared.user_is_self_ids.write().await;
            if self_flag {
                self_ids.insert(id);
            } else {
                self_ids.remove(&id);
            }
        }
    }

    /// Seeds a mock legacy chat (used for `messages.getChats` / `OriginRef::ChatPhoto`).
    pub async fn seed_chat(&self, spec: MockChatSpec) {
        self.shared.chats.write().await.insert(spec.id, spec);
    }

    /// Seeds a mock channel/supergroup (used for `channels.getChannels` / `OriginRef::ChatPhoto`).
    pub async fn seed_channel(&self, spec: MockChannelSpec) {
        self.shared.channels.write().await.insert(spec.id, spec);
    }

    /// Marks or clears a channel as unjoined (excluded from `messages.getDialogs`).
    pub async fn set_channel_unjoined(&self, channel_id: i64, unjoined: bool) {
        let mut set = self.shared.unjoined_channels.write().await;
        if unjoined {
            set.insert(channel_id);
        } else {
            set.remove(&channel_id);
        }
    }

    /// Seeds a public channel/megagroup NOT present in `messages.getDialogs` (unjoined peer).
    pub async fn seed_unjoined_channel(&self, spec: MockChannelSpec) {
        let id = spec.id;
        self.shared.channels.write().await.insert(id, spec);
        self.shared.unjoined_channels.write().await.insert(id);
    }

    /// Configures synthetic auth / 2FA / QR / logout behavior.
    pub async fn configure_auth(&self, f: impl FnOnce(&mut MockAuthConfig)) {
        let mut guard = self.shared.auth_cfg.write().await;
        f(&mut guard);
    }

    /// Resets the QR login poll counter.
    pub fn reset_qr_polls(&self) {
        self.shared.qr_poll_counts.store(0, Ordering::Release);
    }

    /// Seeds a forbidden channel returned as `ChannelForbidden` in `messages.getDialogs`.
    pub async fn seed_forbidden_channel(&self, channel_id: i64, title: impl Into<String>) {
        self.shared
            .forbidden_channels
            .write()
            .await
            .insert(channel_id, title.into());
    }

    /// Associates a linked discussion chat ID with a broadcast channel (`channels.getFullChannel`).
    pub async fn set_channel_linked_chat(&self, channel_id: i64, linked_chat_id: i64) {
        self.shared
            .channel_linked_chats
            .write()
            .await
            .insert(channel_id, linked_chat_id);
    }

    /// Seeds forum topics for a forum channel (`messages.getForumTopics`).
    pub async fn seed_forum_topics(&self, channel_id: i64, topics: Vec<MockForumTopicSpec>) {
        self.shared
            .forum_topics
            .write()
            .await
            .insert(channel_id, topics);
    }

    /// Seeds participants for a channel bucket (`"recent"`, `"admins"`, `"kicked"`, `"banned"`, `"bots"`).
    pub async fn seed_channel_participants(
        &self,
        channel_id: i64,
        bucket: &str,
        user_ids: Vec<i64>,
    ) {
        self.shared
            .channel_participants
            .write()
            .await
            .insert((channel_id, bucket.to_string()), user_ids);
    }

    /// Seeds participants for a legacy group chat (`messages.getFullChat`).
    pub async fn seed_chat_participants(&self, chat_id: i64, user_ids: Vec<i64>) {
        self.shared
            .chat_participants
            .write()
            .await
            .insert(chat_id, user_ids);
    }

    /// Seeds a blocked peer (`kind`: `1` = User, `2` = Chat, `3` = Channel).
    pub async fn seed_blocked_peer(&self, kind: i32, id: i64) {
        self.shared.blocked_peers.write().await.push((kind, id));
    }

    /// Seeds raw JPEG bytes for a peer profile/chat photo ID (`InputPeerPhotoFileLocation`).
    pub async fn seed_peer_photo(&self, photo_id: i64, bytes: Vec<u8>) {
        self.shared
            .peer_photos
            .write()
            .await
            .insert(photo_id, bytes);
    }

    /// Registers an arbitrary 256-byte MTProto auth key (for `tdl recover` / external session pre-seeding).
    ///
    /// When `dc_id` is `Some(dc)`, the key is registered for that DC; when `None`, it is registered globally
    /// across all primary/media DCs. Returns the little-endian signed 64-bit `auth_key_id`.
    pub async fn register_auth_key(
        &self,
        bytes: [u8; 256],
        dc_id: Option<i32>,
        authorized: bool,
    ) -> i64 {
        let ak = AuthKey::from_bytes(bytes);
        let key_id = i64::from_le_bytes(ak.key_id());
        if let Some(dc) = dc_id {
            self.shared
                .dynamic_dc_auth_keys
                .write()
                .await
                .insert((dc, key_id), ak);
        } else {
            self.shared
                .global_auth_keys
                .write()
                .await
                .insert(key_id, ak);
        }
        let mut authz = self.shared.authorized_key_ids.write().await;
        if authorized {
            authz.insert(key_id);
        } else {
            authz.remove(&key_id);
        }
        key_id
    }

    /// Clears all entries from `authorized_key_ids` (used by `tdl-mock-dc` E2E startup/reset).
    pub async fn clear_authorized_keys(&self) {
        self.shared.authorized_key_ids.write().await.clear();
    }

    /// Returns recorded outgoing `sendMessage` / `sendMedia` / `sendMultiMedia` / `forwardMessages` metadata.
    pub async fn sent_records(&self) -> Vec<MockSentRecord> {
        self.shared.sent_records.lock().await.clone()
    }

    /// Clears recorded outgoing message metadata (`send*` and `forwardMessages`).
    pub async fn clear_sent_records(&self) {
        self.shared.sent_records.lock().await.clear();
    }

    /// Selectively clears `send*` records and/or `forwardMessages` records.
    pub async fn clear_sent_records_kind(&self, clear_sent: bool, clear_forwarded: bool) {
        let mut guard = self.shared.sent_records.lock().await;
        guard.retain(|rec| {
            let is_fwd =
                rec.constructor_id == tl::functions::messages::ForwardMessages::CONSTRUCTOR_ID;
            if is_fwd {
                !clear_forwarded
            } else {
                !clear_sent
            }
        });
    }

    /// Clears only `forwardMessages` records.
    pub async fn clear_forwarded(&self) {
        self.clear_sent_records_kind(false, true).await;
    }

    /// Clears uploaded parts and `saveBigFilePart` flags.
    pub async fn clear_uploaded(&self) {
        self.shared.uploaded_parts.lock().await.clear();
        self.shared.uploaded_big_flags.lock().await.clear();
    }

    /// Returns the chronologically ordered global RPC audit log across all DCs.
    pub async fn audit_log(&self) -> Vec<MockAuditEntry> {
        self.shared.audit_log.lock().await.clone()
    }

    /// Clears both the global audit log and all per-DC `request_log` entries.
    pub async fn clear_audit_log(&self) {
        self.shared.audit_log.lock().await.clear();
        for h in [
            &self.dc1_primary,
            &self.dc1_media,
            &self.dc2_primary,
            &self.dc2_media,
            &self.dc4_primary,
            &self.dc4_media,
            &self.dc203_cdn,
        ] {
            h.metrics.request_log.lock().await.clear();
        }
    }

    /// Returns currently active takeout session IDs.
    pub async fn active_takeouts(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self
            .shared
            .active_takeouts
            .read()
            .await
            .iter()
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Creates a [`TdlSession`] pre-seeded with mock primary/media endpoints & DC1/DC2/DC4 keys
    /// (CDN DC203 has NO pre-seeded key so real RSA+DH runs over the wire).
    pub fn build_client_session(&self) -> Arc<TdlSession> {
        let session = TdlSession::new(1);
        session.set_dc_endpoint(
            1,
            self.dc1_primary.addr,
            Some(self.dc1_key_bytes),
            false,
            false,
        );
        session.set_dc_endpoint(1, self.dc1_media.addr, None, true, false);
        session.set_dc_endpoint(
            2,
            self.dc2_primary.addr,
            Some(self.dc2_key_bytes),
            false,
            false,
        );
        session.set_dc_endpoint(2, self.dc2_media.addr, None, true, false);
        session.set_dc_endpoint(
            4,
            self.dc4_primary.addr,
            Some(self.dc4_key_bytes),
            false,
            false,
        );
        session.set_dc_endpoint(4, self.dc4_media.addr, None, true, false);
        session.set_dc_endpoint(203, self.dc203_cdn.addr, None, false, true);
        Arc::new(session)
    }

    /// Seeds a deterministic synthetic file on DC 1 (also registering a CDN token for it).
    pub async fn seed_file(&self, file_id: i64, bytes: Vec<u8>) -> FileLocation {
        self.seed_file_with_options(file_id, bytes, MockFileSeedOptions::default())
            .await
    }

    /// Seeds a synthetic file on a specific DC (also registering a CDN token for it).
    pub async fn seed_file_on_dc(
        &self,
        file_id: i64,
        bytes: Vec<u8>,
        dc_id: i32,
        cdn_iv: Option<[u8; 16]>,
    ) -> FileLocation {
        self.seed_file_with_options(
            file_id,
            bytes,
            MockFileSeedOptions {
                dc_id: Some(dc_id),
                cdn_iv,
                ..MockFileSeedOptions::default()
            },
        )
        .await
    }

    /// Seeds a synthetic file with full per-file DC/CDN/file_reference options.
    pub async fn seed_file_with_options(
        &self,
        file_id: i64,
        bytes: Vec<u8>,
        opts: MockFileSeedOptions,
    ) -> FileLocation {
        let dc_id = opts.dc_id.unwrap_or(1);
        let token = opts
            .file_token
            .unwrap_or_else(|| format!("cdn_token_{file_id}").into_bytes());
        let enc_key = opts.cdn_key.unwrap_or_else(|| {
            let mut k = [0u8; 32];
            for (i, b) in k.iter_mut().enumerate() {
                *b = ((i as i64 * 17 + file_id) & 0xff) as u8;
            }
            k
        });
        let enc_iv = opts.cdn_iv.unwrap_or_else(|| {
            let mut iv = [0u8; 16];
            // Deliberately non-zero last 4 bytes of IV to verify iv[12..16] replacement!
            for (i, b) in iv.iter_mut().enumerate() {
                *b = ((i as i64 * 31 + 9 + file_id) & 0xff) as u8;
            }
            iv
        });
        let reupload_token = opts
            .reupload_token
            .unwrap_or_else(|| b"reup_req_tok".to_vec());

        self.shared.files.write().await.insert(file_id, bytes);
        let default_ref = self.shared.fresh_file_ref.read().await.clone();
        let initial_ref = opts.file_ref.clone().unwrap_or_else(|| default_ref.clone());
        let refreshed_ref = opts.refreshed_ref.or(opts.file_ref);
        self.shared.per_file_meta.write().await.insert(
            file_id,
            MockFileMeta {
                dc_id: opts.dc_id,
                cdn_enabled: opts.cdn_enabled,
                cdn_corrupt_hash: opts.cdn_corrupt_hash,
                file_ref: Some(initial_ref.clone()),
                refreshed_ref,
                ref_expired: opts.ref_expired,
                rejected_expired_once: false,
            },
        );
        self.shared.cdn_tokens.write().await.insert(
            token,
            CdnMockFile {
                file_id,
                encryption_key: enc_key,
                encryption_iv: enc_iv,
                reupload_token,
                corrupt_hash: opts.cdn_corrupt_hash,
            },
        );

        FileLocation::Document {
            dc_id,
            id: file_id,
            access_hash: file_id * 111,
            file_reference: initial_ref,
            thumb_size: None,
        }
    }

    /// Seeds a mock message (used for `FILE_REFERENCE_EXPIRED` refresh and media groups).
    pub async fn seed_message(&self, spec: MockMessageSpec) {
        self.shared
            .messages
            .write()
            .await
            .insert((spec.peer_id, spec.id), spec);
    }

    /// Seeds a mock message with rich metadata (date, reply/thread IDs, noforwards, service/text-only, photo/MIME).
    pub async fn seed_message_rich(&self, spec: MockMessageSpec, extras: MockMessageExtras) {
        let key = (spec.peer_id, spec.id);
        self.shared.messages.write().await.insert(key, spec);
        self.shared.message_extras.write().await.insert(key, extras);
    }

    /// Updates the fresh `file_reference` returned by `messages.getMessages` / `channels.getMessages`.
    pub async fn set_fresh_file_ref(&self, r: Vec<u8>) {
        *self.shared.fresh_file_ref.write().await = r;
    }

    /// Applies E2E default `self_user` (`1001 @mockuser`) and seeds channel `2001 (@testchannel)` + msg `10`.
    pub async fn seed_default_e2e(&self) {
        {
            let mut auth_cfg = self.shared.auth_cfg.write().await;
            auth_cfg.user_id = 1001;
            auth_cfg.username = Some("mockuser".to_string());
            auth_cfg.first_name = Some("Mock".to_string());
            auth_cfg.last_name = Some("User".to_string());
            auth_cfg.phone = Some("8613858528382".to_string());
            auth_cfg.qr_polls_before_success = 1;
        }
        self.seed_user_with_flags(
            MockUserSpec {
                id: 1001,
                access_hash: 111_122_223_333,
                username: Some("mockuser".to_string()),
                first_name: Some("Mock".to_string()),
                last_name: Some("User".to_string()),
                phone: Some("8613858528382".to_string()),
                photo_id: None,
            },
            false,
            true,
        )
        .await;
        self.seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 222_233_334_444,
            title: "Test Channel 测试频道".to_string(),
            username: Some("testchannel".to_string()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
        self.seed_channel_participants(2001, "recent", vec![1001])
            .await;
        self.seed_message_rich(
            MockMessageSpec {
                id: 10,
                peer_id: 2001,
                grouped_id: None,
                text: "Hello from mock channel".to_string(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
                file_ref: Vec::new(),
            },
            MockMessageExtras {
                date: Some(1_700_000_000),
                has_media: false,
                ..MockMessageExtras::default()
            },
        )
        .await;
    }

    /// Resets all cluster state, faults, metrics, audit logs, and auth config in-place without rebinding TCP ports.
    ///
    /// When `e2e_defaults` is true, `authorized_key_ids` is cleared and E2E auth defaults are applied;
    /// when `seed_default` is true, default channel `2001 (@testchannel)` + msg `10` are seeded.
    pub async fn reset(&self, e2e_defaults: bool, seed_default: bool) {
        self.shared.dynamic_dc_auth_keys.write().await.clear();
        self.shared.global_auth_keys.write().await.clear();
        self.shared.cdn_session_keys.write().await.clear();
        self.shared.files.write().await.clear();
        self.shared.per_file_meta.write().await.clear();
        self.shared.peer_photos.write().await.clear();
        self.shared.cdn_tokens.write().await.clear();
        self.shared.messages.write().await.clear();
        self.shared.message_extras.write().await.clear();
        self.shared.users.write().await.clear();
        self.shared.bot_user_ids.write().await.clear();
        self.shared.user_is_self_ids.write().await.clear();
        self.shared.chats.write().await.clear();
        self.shared.channels.write().await.clear();
        self.shared.unjoined_channels.write().await.clear();
        self.shared.forbidden_channels.write().await.clear();
        self.shared.channel_linked_chats.write().await.clear();
        self.shared.forum_topics.write().await.clear();
        self.shared.channel_participants.write().await.clear();
        self.shared.chat_participants.write().await.clear();
        self.shared.blocked_peers.write().await.clear();
        self.shared.sent_records.lock().await.clear();
        self.shared.uploaded_parts.lock().await.clear();
        self.shared.uploaded_big_flags.lock().await.clear();
        self.shared.exported_auths.lock().await.clear();
        *self.shared.fresh_file_ref.write().await = vec![0xaa, 0xbb, 0xcc, 0xdd];
        self.faults.clear_rules(true).await;

        {
            let mut authz = self.shared.authorized_key_ids.write().await;
            authz.clear();
            if !e2e_defaults {
                for ak in self.shared.dc_auth_keys.values() {
                    authz.insert(i64::from_le_bytes(ak.key_id()));
                }
            }
        }
        {
            let mut cfg = self.shared.auth_cfg.write().await;
            *cfg = MockAuthConfig::default();
            if e2e_defaults {
                cfg.user_id = 1001;
                cfg.username = Some("mockuser".to_string());
                cfg.first_name = Some("Mock".to_string());
                cfg.last_name = Some("User".to_string());
                cfg.phone = Some("8613858528382".to_string());
                cfg.qr_polls_before_success = 1;
            }
        }

        self.shared.qr_poll_counts.store(0, Ordering::Release);
        self.shared.takeout_counter.store(9000, Ordering::Release);
        self.shared.active_takeouts.write().await.clear();
        self.shared.active_takeout_owners.write().await.clear();
        self.shared.next_sent_msg_id.store(5000, Ordering::Release);
        self.shared.audit_seq.store(1, Ordering::Release);
        self.clear_audit_log().await;
        for h in [
            &self.dc1_primary,
            &self.dc1_media,
            &self.dc2_primary,
            &self.dc2_media,
            &self.dc4_primary,
            &self.dc4_media,
            &self.dc203_cdn,
        ] {
            h.metrics.distinct_session_ids.lock().await.clear();
            h.metrics.get_file_offsets.lock().await.clear();
            h.metrics.get_cdn_file_hashes_offsets.lock().await.clear();
        }

        if seed_default {
            self.seed_default_e2e().await;
        }
    }

    /// Captures a complete state snapshot for `/v1/state`.
    pub async fn state_snapshot(&self) -> MockClusterStateSnapshot {
        let dc_ports = self.dc_ports();
        let audit_log = self.audit_log().await;
        let sent_records = self.sent_records().await;
        let uploaded_parts = self.shared.uploaded_parts.lock().await.clone();
        let uploaded_big_flags = self.shared.uploaded_big_flags.lock().await.clone();
        let active_takeouts = self.active_takeouts().await;
        let triggered_history = self.faults.snapshot().await.triggered_history;
        let mut authorized_key_ids: Vec<i64> = self
            .shared
            .authorized_key_ids
            .read()
            .await
            .iter()
            .copied()
            .collect();
        authorized_key_ids.sort_unstable();

        let mut auth_keys = BTreeMap::new();
        for ak in self.shared.dc_auth_keys.values() {
            auth_keys.insert(i64::from_le_bytes(ak.key_id()), ak.to_bytes().to_vec());
        }
        for ak in self.shared.dynamic_dc_auth_keys.read().await.values() {
            auth_keys.insert(i64::from_le_bytes(ak.key_id()), ak.to_bytes().to_vec());
        }
        for (&kid, ak) in self.shared.global_auth_keys.read().await.iter() {
            auth_keys.insert(kid, ak.to_bytes().to_vec());
        }

        let channels_map = self.shared.channels.read().await;
        let unjoined = self.shared.unjoined_channels.read().await;
        let linked = self.shared.channel_linked_chats.read().await;
        let topics_map = self.shared.forum_topics.read().await;
        let mut channels = BTreeMap::new();
        for (&id, ch) in channels_map.iter() {
            channels.insert(
                id,
                MockChannelStateDto {
                    id: ch.id,
                    access_hash: ch.access_hash,
                    title: ch.title.clone(),
                    username: ch.username.clone(),
                    broadcast: ch.broadcast,
                    megagroup: ch.megagroup,
                    forum: ch.forum,
                    noforwards: ch.noforwards,
                    unjoined: unjoined.contains(&id),
                    linked_chat_id: linked.get(&id).copied(),
                    topics: topics_map.get(&id).cloned().unwrap_or_default(),
                },
            );
        }

        let cfg = self.shared.auth_cfg.read().await.clone();
        let self_user = MockSelfUserDto {
            id: cfg.user_id,
            access_hash: 999_999,
            username: cfg.username,
            first_name: cfg.first_name,
            last_name: cfg.last_name,
            phone: cfg.phone,
        };

        MockClusterStateSnapshot {
            dc_ports,
            audit_log,
            sent_records,
            uploaded_parts,
            uploaded_big_flags,
            active_takeouts,
            triggered_history,
            authorized_key_ids,
            auth_keys,
            channels,
            self_user,
        }
    }

    /// Returns assembled uploaded bytes + whether `saveBigFilePart` was used.
    pub async fn get_uploaded_file(&self, file_id: i64) -> Option<(Vec<u8>, bool)> {
        let parts = self.shared.uploaded_parts.lock().await;
        let map = parts.get(&file_id)?;
        let mut keys: Vec<i32> = map.keys().copied().collect();
        keys.sort_unstable();
        let mut assembled = Vec::new();
        for k in keys {
            if let Some(chunk) = map.get(&k) {
                assembled.extend_from_slice(chunk);
            }
        }
        let is_big = self
            .shared
            .uploaded_big_flags
            .lock()
            .await
            .get(&file_id)
            .copied()
            .unwrap_or(false);
        Some((assembled, is_big))
    }

    pub fn deterministic_bytes(size: usize, seed: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(size);
        for i in 0..size {
            out.push(((i.wrapping_mul(37) ^ (i >> 8) ^ (seed as usize)) & 0xff) as u8);
        }
        out
    }

    pub fn media_summary_for(
        peer: PeerRefData,
        message_id: i32,
        location: FileLocation,
        size: u64,
    ) -> MediaSummary {
        MediaSummary {
            file_name: Some(format!("file_{message_id}.bin")),
            mime_type: Some("application/octet-stream".to_string()),
            size: Some(size),
            location,
            origin: OriginRef::Message { peer, message_id },
            video_meta: None,
            audio_meta: None,
        }
    }
}

fn spawn_dc(
    listener: TcpListener,
    dc_id: i32,
    is_media_only: bool,
    is_cdn: bool,
    shared: Arc<MockClusterShared>,
) -> MockDcHandle {
    let addr = listener.local_addr().expect("listener addr");
    let metrics = Arc::new(DcMetricsInner::new(dc_id, is_media_only));
    let m_clone = Arc::clone(&metrics);
    let task = tokio::spawn(async move {
        while let Ok((stream, _peer)) = listener.accept().await {
            let s = Arc::clone(&shared);
            let m = Arc::clone(&m_clone);
            tokio::spawn(async move {
                m.on_connect();
                if let Err(err) = handle_dc_connection(
                    stream,
                    dc_id,
                    addr.port(),
                    is_media_only,
                    is_cdn,
                    s,
                    Arc::clone(&m),
                )
                .await
                {
                    eprintln!("mock DC {dc_id} (media={is_media_only}, cdn={is_cdn}) error: {err}");
                }
                m.on_disconnect();
            });
        }
    });

    MockDcHandle {
        dc_id,
        is_media_only,
        is_cdn,
        addr,
        metrics,
        task,
    }
}

async fn handle_dc_connection(
    stream: TcpStream,
    dc_id: i32,
    port: u16,
    is_media_only: bool,
    is_cdn: bool,
    shared: Arc<MockClusterShared>,
    metrics: Arc<DcMetricsInner>,
) -> Result<(), String> {
    let (mut reader, writer) = stream.into_split();
    let mut recv_transport = FullServerTransport::default();
    let writer_state = Arc::new(Mutex::new((FullServerTransport::default(), writer)));
    let mut dh_state = PlainDhState::default();
    let last_msg_id = Arc::new(Mutex::new(0i64));
    let mut connection_cdn_key: Option<AuthKey> = None;
    let conn_layer = Arc::new(AtomicI32::new(0));

    loop {
        let Some(frame) = recv_transport.read_frame(&mut reader).await? else {
            break;
        };
        if frame.len() < 8 {
            return Err("frame too short".into());
        }
        let key_id_bytes = &frame[0..8];
        let key_id_i64 = i64::from_le_bytes(key_id_bytes.try_into().map_err(|_| "key_id")?);

        if key_id_i64 == 0 {
            // Unencrypted plain MTProto packet (CDN or DC RSA+DH handshake)
            let (_msg_id, body) = decode_plain_packet(&frame)?;
            let rsa_key = if is_cdn {
                &shared.cdn_rsa_key
            } else {
                &shared.dc_rsa_key
            };
            let (resp, maybe_key) = dh_state.handle_plain_rpc(&body, rsa_key)?;
            if let Some(auth_key) = maybe_key {
                let mut kid = [0u8; 8];
                kid.copy_from_slice(&auth_key.key_id());
                let kid_val = i64::from_le_bytes(kid);
                if is_cdn {
                    shared
                        .cdn_session_keys
                        .write()
                        .await
                        .insert(kid_val, auth_key.clone());
                } else {
                    shared
                        .dynamic_dc_auth_keys
                        .write()
                        .await
                        .insert((dc_id, kid_val), auth_key.clone());
                }
                connection_cdn_key = Some(auth_key);
            }
            let srv_id = {
                let mut guard = last_msg_id.lock().await;
                next_server_msg_id(&mut guard)
            };
            let out = encode_plain_packet(srv_id, &resp);
            let mut w = writer_state.lock().await;
            let (ref mut send_t, ref mut wr) = *w;
            send_t.write_frame(wr, &out).await?;
            continue;
        }

        let auth_key = if is_cdn {
            let evict_404 = {
                let mut faults = shared.faults.inner.lock().await;
                if faults.evict_cdn_auth_key_once {
                    faults.evict_cdn_auth_key_once = false;
                    true
                } else {
                    false
                }
            };
            if evict_404 {
                shared.cdn_session_keys.write().await.clear();
                let mut w = writer_state.lock().await;
                w.1.write_all(&(-404i32).to_le_bytes())
                    .await
                    .map_err(|e| format!("write -404 status failed: {e}"))?;
                w.1.flush()
                    .await
                    .map_err(|e| format!("flush -404 status failed: {e}"))?;
                continue;
            }
            if let Some(ref k) = connection_cdn_key {
                k.clone()
            } else {
                shared
                    .cdn_session_keys
                    .read()
                    .await
                    .get(&key_id_i64)
                    .cloned()
                    .ok_or_else(|| "unknown CDN auth key".to_string())?
            }
        } else if let Some(k) = shared
            .dynamic_dc_auth_keys
            .read()
            .await
            .get(&(dc_id, key_id_i64))
            .cloned()
        {
            k
        } else if let Some(k) = shared
            .global_auth_keys
            .read()
            .await
            .get(&key_id_i64)
            .cloned()
        {
            k
        } else {
            shared
                .dc_auth_keys
                .get(&dc_id)
                .cloned()
                .ok_or_else(|| format!("unknown auth key for DC {dc_id}"))?
        };

        let msgs = server_decrypt_v2(&frame, &auth_key)?;
        for msg in msgs {
            metrics
                .distinct_session_ids
                .lock()
                .await
                .insert(msg.session_id);

            let mut cur = Cursor::from_slice(&msg.body);
            let Ok(cid) = u32::deserialize(&mut cur) else {
                continue;
            };

            if cid == tl::types::MsgsAck::CONSTRUCTOR_ID {
                continue;
            }
            if cid == tl::functions::GetFutureSalts::CONSTRUCTOR_ID {
                let req = tl::functions::GetFutureSalts::deserialize(&mut cur)
                    .map_err(|e| e.to_string())?;
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i32;
                let salts = tl::enums::FutureSalts::Salts(tl::types::FutureSalts {
                    req_msg_id: msg.msg_id,
                    now,
                    salts: tl::RawVec(
                        (0..req.num.clamp(1, 4))
                            .map(|_| tl::types::FutureSalt {
                                valid_since: now - 60,
                                valid_until: now + 3600,
                                salt: msg.salt,
                            })
                            .collect(),
                    ),
                })
                .to_bytes();
                let srv_id = {
                    let mut guard = last_msg_id.lock().await;
                    next_server_msg_id(&mut guard)
                };
                let pkt = server_encrypt_v2(&auth_key, msg.salt, msg.session_id, srv_id, 0, &salts);
                let mut w = writer_state.lock().await;
                let (ref mut send_t, ref mut wr) = *w;
                send_t.write_frame(wr, &pkt).await?;
                continue;
            }
            if cid == tl::functions::Ping::CONSTRUCTOR_ID {
                let req = tl::functions::Ping::deserialize(&mut cur).map_err(|e| e.to_string())?;
                let pong = tl::enums::Pong::Pong(tl::types::Pong {
                    msg_id: msg.msg_id,
                    ping_id: req.ping_id,
                })
                .to_bytes();
                let srv_id = {
                    let mut guard = last_msg_id.lock().await;
                    next_server_msg_id(&mut guard)
                };
                let pkt = server_encrypt_v2(&auth_key, msg.salt, msg.session_id, srv_id, 0, &pong);
                let mut w = writer_state.lock().await;
                let (ref mut send_t, ref mut wr) = *w;
                send_t.write_frame(wr, &pkt).await?;
                continue;
            }
            if cid == tl::functions::PingDelayDisconnect::CONSTRUCTOR_ID {
                let req = tl::functions::PingDelayDisconnect::deserialize(&mut cur)
                    .map_err(|e| e.to_string())?;
                let pong = tl::enums::Pong::Pong(tl::types::Pong {
                    msg_id: msg.msg_id,
                    ping_id: req.ping_id,
                })
                .to_bytes();
                let srv_id = {
                    let mut guard = last_msg_id.lock().await;
                    next_server_msg_id(&mut guard)
                };
                let pkt = server_encrypt_v2(&auth_key, msg.salt, msg.session_id, srv_id, 0, &pong);
                let mut w = writer_state.lock().await;
                let (ref mut send_t, ref mut wr) = *w;
                send_t.write_frame(wr, &pkt).await?;
                continue;
            }

            // Spawn each RPC concurrently so pipelined requests on the same socket
            // genuinely execute in parallel on the server!
            let s = Arc::clone(&shared);
            let m = Arc::clone(&metrics);
            let ws = Arc::clone(&writer_state);
            let ak = auth_key.clone();
            let lmi = Arc::clone(&last_msg_id);
            let cl = Arc::clone(&conn_layer);
            tokio::spawn(async move {
                match dispatch_rpc(
                    dc_id,
                    port,
                    is_media_only,
                    key_id_i64,
                    msg.session_id,
                    msg.msg_id,
                    &msg.body,
                    &cl,
                    &s,
                    &m,
                )
                .await
                {
                    RpcDispatchOutcome::Reply(rpc_bytes) => {
                        let mut w = ws.lock().await;
                        let srv_id = {
                            let mut guard = lmi.lock().await;
                            next_server_msg_id(&mut guard)
                        };
                        let pkt =
                            server_encrypt_v2(&ak, msg.salt, msg.session_id, srv_id, 0, &rpc_bytes);
                        let (ref mut send_t, ref mut wr) = *w;
                        let _ = send_t.write_frame(wr, &pkt).await;
                    }
                    RpcDispatchOutcome::DropTcp => {
                        let mut w = ws.lock().await;
                        let _ = w.1.shutdown().await;
                    }
                }
            });
        }
    }
    Ok(())
}

enum RpcDispatchOutcome {
    Reply(Vec<u8>),
    DropTcp,
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_rpc(
    dc_id: i32,
    port: u16,
    is_media_only: bool,
    auth_key_id: i64,
    session_id: i64,
    req_msg_id: i64,
    raw_body: &[u8],
    conn_layer: &AtomicI32,
    shared: &Arc<MockClusterShared>,
    metrics: &Arc<DcMetricsInner>,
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

    let seq = shared.audit_seq.fetch_add(1, Ordering::Relaxed);
    shared.audit_log.lock().await.push(MockAuditEntry {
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

    metrics.request_log.lock().await.push(MockRequestRecord {
        dc_id,
        is_media_only,
        session_id,
        constructor_id: cid,
        takeout_id,
    });

    if let Some(tid) = takeout_id
        && !shared.active_takeouts.read().await.contains(&tid)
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

    let matched_generic: Option<GenericFaultRule> = {
        let mut faults = shared.faults.inner.lock().await;
        let match_idx = faults.generic_rules.iter().position(|rule| {
            (rule.rpc_name == rpc_name.as_ref() || rule.rpc_name == "*")
                && rule.dc_id.is_none_or(|d| d == dc_id)
                && rule.file_id.is_none_or(|fid| req_file_id == Some(fid))
                && rule.participant_filter.as_deref().is_none_or(|pf| {
                    participant_bucket.is_some_and(|bucket| {
                        pf.split(',')
                            .any(|part| part.trim().eq_ignore_ascii_case(bucket))
                    })
                })
        });
        if let Some(idx) = match_idx {
            let mut rule = faults.generic_rules[idx].clone();
            let remove = if let Some(ref mut rem) = faults.generic_rules[idx].remaining {
                *rem = rem.saturating_sub(1);
                *rem == 0
            } else {
                false
            };
            let enqueue_then = if remove {
                faults.generic_rules.remove(idx).then_rules
            } else if faults.generic_rules[idx].remaining.is_none() {
                std::mem::take(&mut faults.generic_rules[idx].then_rules)
            } else {
                Vec::new()
            };
            rule.then_rules.clear();
            if !enqueue_then.is_empty() {
                faults.generic_rules.extend(enqueue_then);
            }
            faults.triggered_history.push(format!(
                "{rpc_name}@{dc_id}:{}:{}",
                rule.action.as_str(),
                rule.message
            ));
            Some(rule)
        } else {
            None
        }
    };

    if let Some(rule) = matched_generic {
        match rule.action {
            GenericFaultAction::Pass => {}
            GenericFaultAction::TcpReset => return RpcDispatchOutcome::DropTcp,
            GenericFaultAction::Stall => {
                if rule.stall_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(rule.stall_ms)).await;
                }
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
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    rule.code,
                    &rule.message,
                ));
            }
            GenericFaultAction::CdnReuploadNeeded => {
                if cid == tl::functions::upload::GetCdnFile::CONSTRUCTOR_ID {
                    let res = tl::enums::upload::CdnFile::ReuploadNeeded(
                        tl::types::upload::CdnFileReuploadNeeded {
                            request_token: b"reup_req_tok".to_vec(),
                        },
                    );
                    return RpcDispatchOutcome::Reply(encode_rpc_result(
                        req_msg_id,
                        &res.to_bytes(),
                    ));
                }
            }
        }
    }

    {
        let mut faults = shared.faults.inner.lock().await;
        if let Some(queue) = faults.constructor_flood_waits.get_mut(&cid)
            && !queue.is_empty()
        {
            let (secs, premium) = queue.remove(0);
            let msg = if premium {
                format!("FLOOD_PREMIUM_WAIT_{secs}")
            } else {
                format!("FLOOD_WAIT_{secs}")
            };
            return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 420, &msg));
        }
    }

    match cid {
        tl::functions::help::GetConfig::CONSTRUCTOR_ID => {
            let non_static = shared.faults.snapshot().await.non_static_dc_options;
            let cfg = build_mock_config(dc_id, shared, non_static);
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &cfg.to_bytes()))
        }
        tl::functions::help::GetCdnConfig::CONSTRUCTOR_ID => {
            let cfg = tl::enums::CdnConfig::Config(tl::types::CdnConfig {
                public_keys: vec![tl::enums::CdnPublicKey::Key(tl::types::CdnPublicKey {
                    dc_id: 203,
                    public_key: shared.cdn_rsa_key.pkcs1_pem.clone(),
                })],
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &cfg.to_bytes()))
        }
        tl::functions::help::GetAppConfig::CONSTRUCTOR_ID => {
            let app_cfg = tl::enums::help::AppConfig::Config(tl::types::help::AppConfig {
                hash: 1,
                config: tl::enums::Jsonvalue::JsonObject(tl::types::JsonObject {
                    value: vec![
                        tl::enums::JsonobjectValue::JsonObjectValue(tl::types::JsonObjectValue {
                            key: "small_queue_max_active_operations_count".to_string(),
                            value: tl::enums::Jsonvalue::JsonNumber(tl::types::JsonNumber {
                                value: 5.0,
                            }),
                        }),
                        tl::enums::JsonobjectValue::JsonObjectValue(tl::types::JsonObjectValue {
                            key: "large_queue_max_active_operations_count".to_string(),
                            value: tl::enums::Jsonvalue::JsonNumber(tl::types::JsonNumber {
                                value: 2.0,
                            }),
                        }),
                    ],
                }),
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &app_cfg.to_bytes()))
        }
        tl::functions::auth::LogOut::CONSTRUCTOR_ID => {
            shared.authorized_key_ids.write().await.remove(&auth_key_id);
            let res = tl::enums::auth::LoggedOut::Out(tl::types::auth::LoggedOut {
                future_auth_token: None,
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::auth::SendCode::CONSTRUCTOR_ID => {
            let Ok(_req) = tl::functions::auth::SendCode::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let auth_cfg = shared.auth_cfg.read().await.clone();
            if let Some(target_dc) = auth_cfg.phone_migrate_dc
                && target_dc != dc_id
            {
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    303,
                    &format!("PHONE_MIGRATE_{target_dc}"),
                ));
            }
            let sent = tl::enums::auth::SentCode::Code(tl::types::auth::SentCode {
                r#type: tl::enums::auth::SentCodeType::App(tl::types::auth::SentCodeTypeApp {
                    length: auth_cfg.expected_phone_code.len() as i32,
                }),
                phone_code_hash: "mock_code_hash".to_string(),
                next_type: None,
                timeout: Some(60),
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &sent.to_bytes()))
        }
        tl::functions::auth::SignIn::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::auth::SignIn::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let auth_cfg = shared.auth_cfg.read().await.clone();
            if req.phone_code_hash != "mock_code_hash" {
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "PHONE_CODE_EXPIRED",
                ));
            }
            if req.phone_code.as_deref() != Some(auth_cfg.expected_phone_code.as_str()) {
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "PHONE_CODE_INVALID",
                ));
            }
            if auth_cfg.require_2fa {
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    401,
                    "SESSION_PASSWORD_NEEDED",
                ));
            }
            shared.authorized_key_ids.write().await.insert(auth_key_id);
            let auth = mock_authorization_with(&auth_cfg);
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &auth.to_bytes()))
        }
        tl::functions::account::GetPassword::CONSTRUCTOR_ID => {
            let auth_cfg = shared.auth_cfg.read().await.clone();
            let pwd = auth_cfg.srp_password.as_deref().unwrap_or(b"");
            let g_b = srp_compute_g_b(
                pwd,
                &auth_cfg.srp_salt1,
                &auth_cfg.srp_salt2,
                &TEST_DH_PRIME,
                3,
                &auth_cfg.srp_b_secret,
            );
            let algo =
                tl::enums::PasswordKdfAlgo::Sha256Sha256Pbkdf2Hmacsha512iter100000Sha256ModPow(
                    tl::types::PasswordKdfAlgoSha256Sha256Pbkdf2Hmacsha512iter100000Sha256ModPow {
                        salt1: auth_cfg.srp_salt1.clone(),
                        salt2: auth_cfg.srp_salt2.clone(),
                        g: 3,
                        p: TEST_DH_PRIME.to_vec(),
                    },
                );
            let resp = tl::enums::account::Password::Password(tl::types::account::Password {
                has_recovery: false,
                has_secure_values: false,
                has_password: true,
                current_algo: Some(algo.clone()),
                srp_b: Some(g_b),
                srp_id: Some(auth_cfg.srp_id),
                hint: auth_cfg.srp_hint.clone(),
                email_unconfirmed_pattern: None,
                new_algo: algo,
                new_secure_algo: tl::enums::SecurePasswordKdfAlgo::Unknown,
                secure_random: vec![0x33u8; 256],
                pending_reset_date: None,
                login_email_pattern: None,
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &resp.to_bytes()))
        }
        tl::functions::auth::CheckPassword::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::auth::CheckPassword::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let auth_cfg = shared.auth_cfg.read().await.clone();
            let tl::enums::InputCheckPasswordSrp::Srp(srp) = req.password else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "PASSWORD_HASH_INVALID",
                ));
            };
            let valid = if let Some(pwd) = auth_cfg.srp_password.as_deref() {
                srp.srp_id == auth_cfg.srp_id
                    && srp_verify_m1(
                        pwd,
                        &auth_cfg.srp_salt1,
                        &auth_cfg.srp_salt2,
                        &TEST_DH_PRIME,
                        3,
                        &auth_cfg.srp_b_secret,
                        &srp.a,
                        &srp.m1,
                    )
            } else {
                srp.srp_id == auth_cfg.srp_id && !srp.a.is_empty() && !srp.m1.is_empty()
            };
            if !valid {
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "PASSWORD_HASH_INVALID",
                ));
            }
            shared.authorized_key_ids.write().await.insert(auth_key_id);
            let auth = mock_authorization_with(&auth_cfg);
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &auth.to_bytes()))
        }
        tl::functions::auth::ExportLoginToken::CONSTRUCTOR_ID => {
            let Ok(_req) = tl::functions::auth::ExportLoginToken::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let auth_cfg = shared.auth_cfg.read().await.clone();
            let poll_idx = shared.qr_poll_counts.fetch_add(1, Ordering::AcqRel);
            if poll_idx < auth_cfg.qr_polls_before_success {
                let res = tl::enums::auth::LoginToken::Token(tl::types::auth::LoginToken {
                    expires: 1_900_000_000,
                    token: b"mock_qr_token_bytes".to_vec(),
                });
                return RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()));
            }
            if let Some(target_dc) = auth_cfg.qr_migrate_dc
                && target_dc != dc_id
            {
                let res =
                    tl::enums::auth::LoginToken::MigrateTo(tl::types::auth::LoginTokenMigrateTo {
                        dc_id: target_dc,
                        token: b"mock_qr_migrate_tok".to_vec(),
                    });
                return RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()));
            }
            if auth_cfg.qr_requires_2fa
                && !shared
                    .authorized_key_ids
                    .read()
                    .await
                    .contains(&auth_key_id)
            {
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    401,
                    "SESSION_PASSWORD_NEEDED",
                ));
            }
            shared.authorized_key_ids.write().await.insert(auth_key_id);
            let res = tl::enums::auth::LoginToken::Success(tl::types::auth::LoginTokenSuccess {
                authorization: mock_authorization_with(&auth_cfg),
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::auth::ImportLoginToken::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::auth::ImportLoginToken::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            if req.token != b"mock_qr_migrate_tok" {
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "AUTH_TOKEN_EXPIRED",
                ));
            }
            let auth_cfg = shared.auth_cfg.read().await.clone();
            if auth_cfg.qr_requires_2fa
                && !shared
                    .authorized_key_ids
                    .read()
                    .await
                    .contains(&auth_key_id)
            {
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    401,
                    "SESSION_PASSWORD_NEEDED",
                ));
            }
            shared.authorized_key_ids.write().await.insert(auth_key_id);
            let res = tl::enums::auth::LoginToken::Success(tl::types::auth::LoginTokenSuccess {
                authorization: mock_authorization_with(&auth_cfg),
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::auth::ExportAuthorization::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::auth::ExportAuthorization::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let auth_id = 77_000i64 + i64::from(req.dc_id);
            let bytes = format!("exported_auth_for_dc_{}", req.dc_id).into_bytes();
            shared
                .exported_auths
                .lock()
                .await
                .insert(auth_id, bytes.clone());
            let res = tl::enums::auth::ExportedAuthorization::Authorization(
                tl::types::auth::ExportedAuthorization { id: auth_id, bytes },
            );
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::auth::ImportAuthorization::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::auth::ImportAuthorization::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let stored = shared.exported_auths.lock().await.get(&req.id).cloned();
            if stored.as_deref() != Some(req.bytes.as_slice()) {
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "AUTH_BYTES_INVALID",
                ));
            }
            shared.authorized_key_ids.write().await.insert(auth_key_id);
            let auth_cfg = shared.auth_cfg.read().await.clone();
            let auth = mock_authorization_with(&auth_cfg);
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &auth.to_bytes()))
        }
        tl::functions::account::InitTakeoutSession::CONSTRUCTOR_ID => {
            if let Some(secs) = shared
                .faults
                .inner
                .lock()
                .await
                .next_takeout_init_delay
                .take()
            {
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    420,
                    &format!("TAKEOUT_INIT_DELAY_{secs}"),
                ));
            }
            let tid = shared.takeout_counter.fetch_add(1, Ordering::Relaxed);
            shared.active_takeouts.write().await.insert(tid);
            shared
                .active_takeout_owners
                .write()
                .await
                .insert(tid, auth_key_id);
            let res = tl::enums::account::Takeout::Takeout(tl::types::account::Takeout { id: tid });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::account::FinishTakeoutSession::CONSTRUCTOR_ID => {
            let _ = tl::functions::account::FinishTakeoutSession::deserialize(&mut cur);
            if let Some(tid) = takeout_id {
                shared.active_takeouts.write().await.remove(&tid);
                shared.active_takeout_owners.write().await.remove(&tid);
            } else {
                let mut owners = shared.active_takeout_owners.write().await;
                let owned: Vec<i64> = owners
                    .iter()
                    .filter_map(|(&tid, &owner)| (owner == auth_key_id).then_some(tid))
                    .collect();
                let mut active = shared.active_takeouts.write().await;
                if owned.is_empty() {
                    active.clear();
                } else {
                    for tid in owned {
                        active.remove(&tid);
                        owners.remove(&tid);
                    }
                }
            }
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &true.to_bytes()))
        }
        tl::functions::contacts::ResolveUsername::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::contacts::ResolveUsername::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let target = req.username.trim_start_matches('@').to_ascii_lowercase();
            let ch_map = shared.channels.read().await;
            if let Some(ch) = ch_map.values().find(|c| {
                c.username
                    .as_deref()
                    .is_some_and(|u| u.eq_ignore_ascii_case(&target))
            }) {
                let res =
                    tl::enums::contacts::ResolvedPeer::Peer(tl::types::contacts::ResolvedPeer {
                        peer: tl::enums::Peer::Channel(tl::types::PeerChannel {
                            channel_id: ch.id,
                        }),
                        chats: vec![build_tl_channel(ch)],
                        users: Vec::new(),
                    });
                return RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()));
            }
            drop(ch_map);
            let users_map = shared.users.read().await;
            let bot_ids = shared.bot_user_ids.read().await;
            let self_ids = shared.user_is_self_ids.read().await;
            if let Some(u) = users_map.values().find(|u| {
                u.username
                    .as_deref()
                    .is_some_and(|un| un.eq_ignore_ascii_case(&target))
            }) {
                let res =
                    tl::enums::contacts::ResolvedPeer::Peer(tl::types::contacts::ResolvedPeer {
                        peer: tl::enums::Peer::User(tl::types::PeerUser { user_id: u.id }),
                        chats: Vec::new(),
                        users: vec![build_tl_user_with(
                            u,
                            self_ids.contains(&u.id),
                            bot_ids.contains(&u.id),
                        )],
                    });
                return RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()));
            }
            RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "USERNAME_NOT_OCCUPIED"))
        }
        tl::functions::contacts::GetBlocked::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::contacts::GetBlocked::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let list = shared.blocked_peers.read().await;
            let total = list.len();
            let start = req.offset.max(0) as usize;
            let limit = req.limit.max(0) as usize;
            let slice: Vec<tl::enums::PeerBlocked> = list
                .iter()
                .skip(start)
                .take(limit)
                .map(|&(kind, id)| {
                    let peer_id = match kind {
                        2 => tl::enums::Peer::Chat(tl::types::PeerChat { chat_id: id }),
                        3 => tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: id }),
                        _ => tl::enums::Peer::User(tl::types::PeerUser { user_id: id }),
                    };
                    tl::enums::PeerBlocked::Blocked(tl::types::PeerBlocked {
                        peer_id,
                        date: 1_700_000_000,
                    })
                })
                .collect();
            let res = if total > limit || start > 0 {
                tl::enums::contacts::Blocked::Slice(tl::types::contacts::BlockedSlice {
                    count: total as i32,
                    blocked: slice,
                    chats: Vec::new(),
                    users: Vec::new(),
                })
            } else {
                tl::enums::contacts::Blocked::Blocked(tl::types::contacts::Blocked {
                    blocked: slice,
                    chats: Vec::new(),
                    users: Vec::new(),
                })
            };
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::messages::GetDialogs::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetDialogs::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let res = handle_get_dialogs(req, shared).await;
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::messages::GetForumTopics::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetForumTopics::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let self_uid = shared.auth_cfg.read().await.user_id;
            let peer_id = extract_input_peer_id_with_self(&req.peer, self_uid).unwrap_or(0);
            let res = handle_forum_topics_query(
                peer_id,
                req.q.as_deref(),
                None,
                req.offset_topic,
                req.limit,
                shared,
            )
            .await;
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::messages::GetForumTopicsById::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetForumTopicsById::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let self_uid = shared.auth_cfg.read().await.user_id;
            let peer_id = extract_input_peer_id_with_self(&req.peer, self_uid).unwrap_or(0);
            let topic_set: HashSet<i32> = req.topics.into_iter().collect();
            let res =
                handle_forum_topics_query(peer_id, None, Some(&topic_set), 0, 100, shared).await;
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        LEGACY_CHANNELS_GET_FORUM_TOPICS_CID => {
            let Ok(flags) = u32::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let Ok(channel) = tl::enums::InputChannel::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let q = if flags & 1 != 0 {
                match String::deserialize(&mut cur) {
                    Ok(s) => Some(s),
                    Err(_) => {
                        return RpcDispatchOutcome::Reply(encode_rpc_error(
                            req_msg_id,
                            400,
                            "BAD_REQUEST",
                        ));
                    }
                }
            } else {
                None
            };
            let Ok(_offset_date) = i32::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let Ok(_offset_id) = i32::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let Ok(offset_topic) = i32::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let Ok(limit) = i32::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let peer_id = match channel {
                tl::enums::InputChannel::Channel(c) => c.channel_id,
                _ => 0,
            };
            let res =
                handle_forum_topics_query(peer_id, q.as_deref(), None, offset_topic, limit, shared)
                    .await;
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::channels::GetFullChannel::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::channels::GetFullChannel::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let ch_id = match req.channel {
                tl::enums::InputChannel::Channel(c) => c.channel_id,
                _ => 0,
            };
            let linked_id = shared
                .channel_linked_chats
                .read()
                .await
                .get(&ch_id)
                .copied();
            let ch_map = shared.channels.read().await;
            let mut chats = Vec::new();
            if let Some(ch) = ch_map.get(&ch_id) {
                chats.push(build_tl_channel(ch));
            }
            if let Some(lid) = linked_id
                && let Some(linked_ch) = ch_map.get(&lid)
            {
                chats.push(build_tl_channel(linked_ch));
            }
            let full = tl::enums::messages::ChatFull::Full(tl::types::messages::ChatFull {
                full_chat: tl::enums::ChatFull::ChannelFull(tl::types::ChannelFull {
                    can_view_participants: true,
                    can_set_username: false,
                    can_set_stickers: false,
                    hidden_prehistory: false,
                    can_set_location: false,
                    has_scheduled: false,
                    can_view_stats: false,
                    blocked: false,
                    can_delete_channel: false,
                    antispam: false,
                    participants_hidden: false,
                    translations_disabled: false,
                    stories_pinned_available: false,
                    view_forum_as_messages: false,
                    restricted_sponsored: false,
                    can_view_revenue: false,
                    paid_media_allowed: false,
                    can_view_stars_revenue: false,
                    paid_reactions_available: false,
                    stargifts_available: false,
                    paid_messages_available: false,
                    has_welcome_messages: false,
                    id: ch_id,
                    about: String::new(),
                    participants_count: None,
                    admins_count: None,
                    kicked_count: None,
                    banned_count: None,
                    online_count: None,
                    read_inbox_max_id: 0,
                    read_outbox_max_id: 0,
                    unread_count: 0,
                    chat_photo: tl::enums::Photo::Empty(tl::types::PhotoEmpty { id: 0 }),
                    notify_settings: empty_notify_settings(),
                    exported_invite: None,
                    bot_info: Vec::new(),
                    migrated_from_chat_id: None,
                    migrated_from_max_id: None,
                    pinned_msg_id: None,
                    stickerset: None,
                    available_min_id: None,
                    folder_id: None,
                    linked_chat_id: linked_id,
                    location: None,
                    slowmode_seconds: None,
                    slowmode_next_send_date: None,
                    stats_dc: None,
                    pts: 1,
                    call: None,
                    ttl_period: None,
                    pending_suggestions: None,
                    groupcall_default_join_as: None,
                    theme_emoticon: None,
                    requests_pending: None,
                    recent_requesters: None,
                    default_send_as: None,
                    available_reactions: None,
                    reactions_limit: None,
                    stories: None,
                    wallpaper: None,
                    boosts_applied: None,
                    boosts_unrestrict: None,
                    emojiset: None,
                    bot_verification: None,
                    stargifts_count: None,
                    send_paid_messages_stars: None,
                    main_tab: None,
                    guard_bot_id: None,
                    share_theme: None,
                }),
                chats,
                users: Vec::new(),
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &full.to_bytes()))
        }
        tl::functions::messages::GetFullChat::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetFullChat::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let chats_map = shared.chats.read().await;
            let Some(chat_spec) = chats_map.get(&req.chat_id) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    400,
                    "CHAT_ID_INVALID",
                ));
            };
            let chats = vec![build_tl_chat(chat_spec)];
            drop(chats_map);
            let uids = shared
                .chat_participants
                .read()
                .await
                .get(&req.chat_id)
                .cloned()
                .unwrap_or_default();
            let users_map = shared.users.read().await;
            let bot_ids = shared.bot_user_ids.read().await;
            let self_ids = shared.user_is_self_ids.read().await;
            let self_uid = shared.auth_cfg.read().await.user_id;
            let mut participants = Vec::new();
            let mut users = Vec::new();
            for uid in uids {
                if let Some(u) = users_map.get(&uid) {
                    participants.push(tl::enums::ChatParticipant::Participant(
                        tl::types::ChatParticipant {
                            user_id: uid,
                            inviter_id: self_uid,
                            date: 1_700_000_000,
                            rank: None,
                        },
                    ));
                    users.push(build_tl_user_with(
                        u,
                        self_ids.contains(&uid),
                        bot_ids.contains(&uid),
                    ));
                }
            }
            let full = tl::enums::messages::ChatFull::Full(tl::types::messages::ChatFull {
                full_chat: tl::enums::ChatFull::Full(tl::types::ChatFull {
                    can_set_username: false,
                    has_scheduled: false,
                    translations_disabled: false,
                    has_welcome_messages: false,
                    id: req.chat_id,
                    about: String::new(),
                    participants: tl::enums::ChatParticipants::Participants(
                        tl::types::ChatParticipants {
                            chat_id: req.chat_id,
                            participants,
                            version: 1,
                        },
                    ),
                    chat_photo: None,
                    notify_settings: empty_notify_settings(),
                    exported_invite: None,
                    bot_info: None,
                    pinned_msg_id: None,
                    folder_id: None,
                    call: None,
                    ttl_period: None,
                    groupcall_default_join_as: None,
                    theme_emoticon: None,
                    requests_pending: None,
                    recent_requesters: None,
                    available_reactions: None,
                    reactions_limit: None,
                }),
                chats,
                users,
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &full.to_bytes()))
        }
        tl::functions::channels::GetParticipants::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::channels::GetParticipants::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let bucket = participant_bucket_for_filter(&req.filter);
            let query = match &req.filter {
                tl::enums::ChannelParticipantsFilter::ChannelParticipantsKicked(k) => k.q.as_str(),
                tl::enums::ChannelParticipantsFilter::ChannelParticipantsBanned(b) => b.q.as_str(),
                tl::enums::ChannelParticipantsFilter::ChannelParticipantsSearch(s) => s.q.as_str(),
                tl::enums::ChannelParticipantsFilter::ChannelParticipantsContacts(c) => {
                    c.q.as_str()
                }
                tl::enums::ChannelParticipantsFilter::ChannelParticipantsMentions(m) => {
                    m.q.as_deref().unwrap_or("")
                }
                _ => "",
            };
            if shared
                .faults
                .snapshot()
                .await
                .chat_admin_required_filters
                .contains(bucket)
            {
                return RpcDispatchOutcome::Reply(encode_rpc_error(
                    req_msg_id,
                    403,
                    "CHAT_ADMIN_REQUIRED",
                ));
            }
            let ch_id = match req.channel {
                tl::enums::InputChannel::Channel(c) => c.channel_id,
                _ => 0,
            };
            let users_map = shared.users.read().await;
            let bot_ids = shared.bot_user_ids.read().await;
            let self_ids = shared.user_is_self_ids.read().await;
            let ch_participants = shared.channel_participants.read().await;
            let mut uids = if let Some(list) = ch_participants.get(&(ch_id, bucket.to_string())) {
                list.clone()
            } else if matches!(bucket, "search" | "contacts" | "mentions") {
                ch_participants
                    .get(&(ch_id, "recent".to_string()))
                    .cloned()
                    .unwrap_or_default()
            } else if bucket == "bots" {
                ch_participants
                    .get(&(ch_id, "recent".to_string()))
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|uid| bot_ids.contains(uid))
                    .collect()
            } else {
                Vec::new()
            };
            drop(ch_participants);

            if !query.is_empty() {
                let ql = query.to_ascii_lowercase();
                uids.retain(|uid| {
                    users_map.get(uid).is_some_and(|u| {
                        u.username
                            .as_deref()
                            .is_some_and(|s| s.to_ascii_lowercase().contains(&ql))
                            || u.first_name
                                .as_deref()
                                .is_some_and(|s| s.to_ascii_lowercase().contains(&ql))
                            || u.last_name
                                .as_deref()
                                .is_some_and(|s| s.to_ascii_lowercase().contains(&ql))
                    })
                });
            }

            let total = uids.len();
            let eff_limit = if req.limit > 0 {
                req.limit as usize
            } else {
                100
            };
            let mut participants = Vec::new();
            let mut users = Vec::new();
            for uid in uids
                .into_iter()
                .skip(req.offset.max(0) as usize)
                .take(eff_limit)
            {
                if let Some(u) = users_map.get(&uid) {
                    participants.push(tl::enums::ChannelParticipant::Participant(
                        tl::types::ChannelParticipant {
                            user_id: uid,
                            date: 1_700_000_000,
                            subscription_until_date: None,
                            rank: None,
                        },
                    ));
                    users.push(build_tl_user_with(
                        u,
                        self_ids.contains(&uid),
                        bot_ids.contains(&uid),
                    ));
                }
            }
            let chats = shared
                .channels
                .read()
                .await
                .get(&ch_id)
                .map(|c| vec![build_tl_channel(c)])
                .unwrap_or_default();
            let res = tl::enums::channels::ChannelParticipants::Participants(
                tl::types::channels::ChannelParticipants {
                    count: total as i32,
                    participants,
                    chats,
                    users,
                },
            );
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::users::GetUsers::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::users::GetUsers::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let users_map = shared.users.read().await;
            let bot_ids = shared.bot_user_ids.read().await;
            let self_ids = shared.user_is_self_ids.read().await;
            let mut out = Vec::new();
            for iu in req.id {
                match iu {
                    tl::enums::InputUser::UserSelf => {
                        let auth_cfg = shared.auth_cfg.read().await.clone();
                        if auth_cfg.enforce_auth_for_self
                            && !shared
                                .authorized_key_ids
                                .read()
                                .await
                                .contains(&auth_key_id)
                        {
                            return RpcDispatchOutcome::Reply(encode_rpc_error(
                                req_msg_id,
                                401,
                                "AUTH_KEY_UNREGISTERED",
                            ));
                        }
                        if let tl::enums::auth::Authorization::Authorization(a) =
                            mock_authorization_with(&auth_cfg)
                        {
                            out.push(a.user);
                        }
                    }
                    tl::enums::InputUser::User(u) => {
                        if let Some(spec) = users_map.get(&u.user_id) {
                            out.push(build_tl_user_with(
                                spec,
                                self_ids.contains(&u.user_id),
                                bot_ids.contains(&u.user_id),
                            ));
                        }
                    }
                    _ => {}
                }
            }
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &out.to_bytes()))
        }
        tl::functions::messages::GetChats::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetChats::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let chats_map = shared.chats.read().await;
            let mut chats = Vec::new();
            for cid_val in req.id {
                if let Some(spec) = chats_map.get(&cid_val) {
                    chats.push(build_tl_chat(spec));
                }
            }
            let res = tl::enums::messages::Chats::Chats(tl::types::messages::Chats { chats });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::channels::GetChannels::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::channels::GetChannels::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let ch_map = shared.channels.read().await;
            let mut chats = Vec::new();
            for ic in req.id {
                if let tl::enums::InputChannel::Channel(c) = ic
                    && let Some(spec) = ch_map.get(&c.channel_id)
                {
                    chats.push(build_tl_channel(spec));
                }
            }
            let res = tl::enums::messages::Chats::Chats(tl::types::messages::Chats { chats });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::messages::GetMessages::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetMessages::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            refresh_expired_file_refs(shared).await;
            let (msgs, chats, users) = build_mock_messages_any_peer(&req.id, shared).await;
            let res = tl::enums::messages::Messages::Messages(tl::types::messages::Messages {
                messages: msgs,
                topics: Vec::new(),
                chats,
                users,
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::channels::GetMessages::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::channels::GetMessages::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            refresh_expired_file_refs(shared).await;
            let ch_id = match req.channel {
                tl::enums::InputChannel::Channel(c) => c.channel_id,
                _ => 0,
            };
            let (msgs, chats, users) = build_mock_messages_for_peer(ch_id, &req.id, shared).await;
            let res = tl::enums::messages::Messages::ChannelMessages(
                tl::types::messages::ChannelMessages {
                    inexact: false,
                    pts: 1,
                    count: msgs.len() as i32,
                    offset_id_offset: None,
                    messages: msgs,
                    topics: Vec::new(),
                    chats,
                    users,
                },
            );
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::messages::GetHistory::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetHistory::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            refresh_expired_file_refs(shared).await;
            let self_uid = shared.auth_cfg.read().await.user_id;
            let target_peer = extract_input_peer_id_with_self(&req.peer, self_uid);
            let is_channel_peer = target_peer.is_some_and(|pid| {
                matches!(req.peer, tl::enums::InputPeer::Channel(_))
                    || shared
                        .channels
                        .try_read()
                        .is_ok_and(|m| m.contains_key(&pid))
            });
            let (msgs, total, chats, users) = query_mock_history(
                target_peer,
                None,
                req.offset_id,
                req.offset_date,
                req.add_offset,
                req.limit,
                req.max_id,
                req.min_id,
                shared,
            )
            .await;
            let res = if is_channel_peer {
                tl::enums::messages::Messages::ChannelMessages(
                    tl::types::messages::ChannelMessages {
                        inexact: false,
                        pts: 1,
                        count: total as i32,
                        offset_id_offset: None,
                        messages: msgs,
                        topics: Vec::new(),
                        chats,
                        users,
                    },
                )
            } else {
                tl::enums::messages::Messages::Messages(tl::types::messages::Messages {
                    messages: msgs,
                    topics: Vec::new(),
                    chats,
                    users,
                })
            };
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::messages::GetReplies::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::GetReplies::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            refresh_expired_file_refs(shared).await;
            let self_uid = shared.auth_cfg.read().await.user_id;
            let target_peer = extract_input_peer_id_with_self(&req.peer, self_uid);
            let is_channel_peer = target_peer.is_some_and(|pid| {
                matches!(req.peer, tl::enums::InputPeer::Channel(_))
                    || shared
                        .channels
                        .try_read()
                        .is_ok_and(|m| m.contains_key(&pid))
            });
            let (msgs, total, chats, users) = query_mock_history(
                target_peer,
                Some(req.msg_id),
                req.offset_id,
                req.offset_date,
                req.add_offset,
                req.limit,
                req.max_id,
                req.min_id,
                shared,
            )
            .await;
            let res = if is_channel_peer {
                tl::enums::messages::Messages::ChannelMessages(
                    tl::types::messages::ChannelMessages {
                        inexact: false,
                        pts: 1,
                        count: total as i32,
                        offset_id_offset: None,
                        messages: msgs,
                        topics: Vec::new(),
                        chats,
                        users,
                    },
                )
            } else {
                tl::enums::messages::Messages::Messages(tl::types::messages::Messages {
                    messages: msgs,
                    topics: Vec::new(),
                    chats,
                    users,
                })
            };
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()))
        }
        tl::functions::messages::SendMessage::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::SendMessage::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let self_uid = shared.auth_cfg.read().await.user_id;
            let (to_peer_kind, target_peer_id) =
                extract_input_peer_kind_and_id(&req.peer, self_uid);
            {
                let mut faults = shared.faults.inner.lock().await;
                if faults.chat_write_forbidden
                    || target_peer_id
                        .is_some_and(|id| faults.chat_write_forbidden_peers.contains(&id))
                {
                    return RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        403,
                        "CHAT_WRITE_FORBIDDEN",
                    ));
                }
                if !faults.next_send_media_flood_waits.is_empty() {
                    let (secs, premium) = faults.next_send_media_flood_waits.remove(0);
                    let err_msg = if premium {
                        format!("FLOOD_PREMIUM_WAIT_{secs}")
                    } else {
                        format!("FLOOD_WAIT_{secs}")
                    };
                    return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 420, &err_msg));
                }
                if let Some(secs) = faults.next_slowmode_wait.take() {
                    return RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        420,
                        &format!("SLOWMODE_WAIT_{secs}"),
                    ));
                }
            }
            let (reply_to_msg_id, reply_to_top_id) = match &req.reply_to {
                Some(tl::enums::InputReplyTo::Message(m)) => {
                    (Some(m.reply_to_msg_id), m.top_msg_id)
                }
                _ => (None, None),
            };
            let new_id = shared.next_sent_msg_id.fetch_add(1, Ordering::Relaxed) as i32;
            let entities = convert_tl_entities(req.entities.as_deref());
            shared.sent_records.lock().await.push(MockSentRecord {
                constructor_id: cid,
                rpc_name: "messages.sendMessage".to_string(),
                msg_id: Some(new_id),
                msg_ids: vec![new_id],
                to_peer_kind: Some(to_peer_kind.to_string()),
                to_peer_id: target_peer_id,
                reply_to_msg_id,
                reply_to_top_id,
                has_reply_to: req.reply_to.is_some(),
                silent: req.silent,
                message: Some(req.message.clone()),
                media_kind: "text".to_string(),
                has_entities: req.entities.is_some(),
                entities,
                ..MockSentRecord::default()
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(
                req_msg_id,
                &mock_short_sent_updates(new_id).to_bytes(),
            ))
        }
        tl::functions::messages::SendMedia::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::SendMedia::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let self_uid = shared.auth_cfg.read().await.user_id;
            let (to_peer_kind, target_peer_id) =
                extract_input_peer_kind_and_id(&req.peer, self_uid);
            {
                let mut faults = shared.faults.inner.lock().await;
                if faults.chat_write_forbidden
                    || target_peer_id
                        .is_some_and(|id| faults.chat_write_forbidden_peers.contains(&id))
                {
                    return RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        403,
                        "CHAT_WRITE_FORBIDDEN",
                    ));
                }
                if !faults.next_send_media_flood_waits.is_empty() {
                    let (secs, premium) = faults.next_send_media_flood_waits.remove(0);
                    let err_msg = if premium {
                        format!("FLOOD_PREMIUM_WAIT_{secs}")
                    } else {
                        format!("FLOOD_WAIT_{secs}")
                    };
                    return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 420, &err_msg));
                }
                if let Some(secs) = faults.next_slowmode_wait.take() {
                    return RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        420,
                        &format!("SLOWMODE_WAIT_{secs}"),
                    ));
                }
            }
            let (reply_to_msg_id, reply_to_top_id) = match &req.reply_to {
                Some(tl::enums::InputReplyTo::Message(m)) => {
                    (Some(m.reply_to_msg_id), m.top_msg_id)
                }
                _ => (None, None),
            };
            let (
                has_thumb,
                nosound_video,
                force_file,
                has_video_meta,
                has_audio_meta,
                existing_media,
            ) = inspect_tl_input_media(&req.media);
            let media_kind = inspect_tl_input_media_kind(&req.media).to_string();
            let entities = convert_tl_entities(req.entities.as_deref());
            let new_id = shared.next_sent_msg_id.fetch_add(1, Ordering::Relaxed) as i32;
            shared.sent_records.lock().await.push(MockSentRecord {
                constructor_id: cid,
                rpc_name: "messages.sendMedia".to_string(),
                msg_id: Some(new_id),
                msg_ids: vec![new_id],
                to_peer_kind: Some(to_peer_kind.to_string()),
                to_peer_id: target_peer_id,
                reply_to_msg_id,
                reply_to_top_id,
                has_reply_to: req.reply_to.is_some(),
                silent: req.silent,
                message: Some(req.message.clone()),
                media_kind,
                has_entities: req.entities.is_some(),
                entities,
                has_thumb,
                nosound_video,
                force_file,
                has_video_meta,
                has_audio_meta,
                existing_media,
                ..MockSentRecord::default()
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(
                req_msg_id,
                &mock_short_sent_updates(new_id).to_bytes(),
            ))
        }
        tl::functions::messages::SendMultiMedia::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::SendMultiMedia::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let self_uid = shared.auth_cfg.read().await.user_id;
            let (to_peer_kind, target_peer_id) =
                extract_input_peer_kind_and_id(&req.peer, self_uid);
            {
                let mut faults = shared.faults.inner.lock().await;
                if faults.chat_write_forbidden
                    || target_peer_id
                        .is_some_and(|id| faults.chat_write_forbidden_peers.contains(&id))
                {
                    return RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        403,
                        "CHAT_WRITE_FORBIDDEN",
                    ));
                }
                if !faults.next_send_media_flood_waits.is_empty() {
                    let (secs, premium) = faults.next_send_media_flood_waits.remove(0);
                    let err_msg = if premium {
                        format!("FLOOD_PREMIUM_WAIT_{secs}")
                    } else {
                        format!("FLOOD_WAIT_{secs}")
                    };
                    return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 420, &err_msg));
                }
                if let Some(secs) = faults.next_slowmode_wait.take() {
                    return RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        420,
                        &format!("SLOWMODE_WAIT_{secs}"),
                    ));
                }
            }
            let (reply_to_msg_id, reply_to_top_id) = match &req.reply_to {
                Some(tl::enums::InputReplyTo::Message(m)) => {
                    (Some(m.reply_to_msg_id), m.top_msg_id)
                }
                _ => (None, None),
            };
            let mut has_entities = false;
            let mut has_thumb = false;
            let mut nosound_video = false;
            let mut force_file = false;
            let mut has_video_meta = false;
            let mut has_audio_meta = false;
            let mut existing_media = false;
            let mut album_captions = Vec::with_capacity(req.multi_media.len());
            let mut album_media_kinds = Vec::with_capacity(req.multi_media.len());
            let mut album_has_entities = Vec::with_capacity(req.multi_media.len());
            let mut album_entities = Vec::with_capacity(req.multi_media.len());
            for item in &req.multi_media {
                let tl::enums::InputSingleMedia::Media(m) = item;
                let ent = m.entities.is_some();
                has_entities |= ent;
                album_captions.push(m.message.clone());
                album_media_kinds.push(inspect_tl_input_media_kind(&m.media).to_string());
                album_has_entities.push(ent);
                album_entities.push(convert_tl_entities(m.entities.as_deref()));
                let (th, nsv, ff, vm, am, ex) = inspect_tl_input_media(&m.media);
                has_thumb |= th;
                nosound_video |= nsv;
                force_file |= ff;
                has_video_meta |= vm;
                has_audio_meta |= am;
                existing_media |= ex;
            }
            let count = req.multi_media.len().max(1);
            let mut new_ids = Vec::with_capacity(count);
            for _ in 0..count {
                new_ids.push(shared.next_sent_msg_id.fetch_add(1, Ordering::Relaxed) as i32);
            }
            let first_msg = album_captions.first().cloned();
            let first_media_kind = album_media_kinds
                .first()
                .cloned()
                .unwrap_or_else(|| "album".to_string());
            let first_entities = album_entities.first().cloned().unwrap_or_default();
            shared.sent_records.lock().await.push(MockSentRecord {
                constructor_id: cid,
                rpc_name: "messages.sendMultiMedia".to_string(),
                msg_id: new_ids.first().copied(),
                msg_ids: new_ids.clone(),
                to_peer_kind: Some(to_peer_kind.to_string()),
                to_peer_id: target_peer_id,
                reply_to_msg_id,
                reply_to_top_id,
                has_reply_to: req.reply_to.is_some(),
                silent: req.silent,
                message: first_msg,
                media_kind: first_media_kind,
                has_entities,
                entities: first_entities,
                has_thumb,
                nosound_video,
                force_file,
                has_video_meta,
                has_audio_meta,
                existing_media,
                album_captions,
                album_media_kinds,
                album_has_entities,
                album_entities,
                ..MockSentRecord::default()
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(
                req_msg_id,
                &mock_multi_sent_updates(&new_ids).to_bytes(),
            ))
        }
        tl::functions::messages::ForwardMessages::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::messages::ForwardMessages::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            let self_uid = shared.auth_cfg.read().await.user_id;
            let (from_peer_kind, from_peer_id) =
                extract_input_peer_kind_and_id(&req.from_peer, self_uid);
            let (to_peer_kind, to_peer_id) = extract_input_peer_kind_and_id(&req.to_peer, self_uid);
            {
                let mut faults = shared.faults.inner.lock().await;
                if faults.drop_author_forbidden && req.drop_author {
                    return RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        400,
                        "DROP_AUTHOR_FORBIDDEN",
                    ));
                }
                if faults.chat_forwards_restricted {
                    return RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        400,
                        "CHAT_FORWARDS_RESTRICTED",
                    ));
                }
                if faults.chat_write_forbidden
                    || to_peer_id.is_some_and(|id| faults.chat_write_forbidden_peers.contains(&id))
                {
                    return RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        403,
                        "CHAT_WRITE_FORBIDDEN",
                    ));
                }
                if !faults.next_forward_flood_waits.is_empty() {
                    let (secs, premium) = faults.next_forward_flood_waits.remove(0);
                    let err_msg = if premium {
                        format!("FLOOD_PREMIUM_WAIT_{secs}")
                    } else {
                        format!("FLOOD_WAIT_{secs}")
                    };
                    return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 420, &err_msg));
                }
                if let Some(secs) = faults.next_slowmode_wait.take() {
                    return RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        420,
                        &format!("SLOWMODE_WAIT_{secs}"),
                    ));
                }
            }
            // Enforce channel/chat/message noforwards on wire too
            if let Some(fid) = from_peer_id {
                let ch_nf = shared
                    .channels
                    .read()
                    .await
                    .get(&fid)
                    .is_some_and(|c| c.noforwards);
                let chat_nf = shared
                    .chats
                    .read()
                    .await
                    .get(&fid)
                    .is_some_and(|c| c.noforwards);
                let extras = shared.message_extras.read().await;
                let msg_nf = req
                    .id
                    .iter()
                    .any(|&mid| extras.get(&(fid, mid)).is_some_and(|e| e.noforwards));
                if ch_nf || chat_nf || msg_nf {
                    return RpcDispatchOutcome::Reply(encode_rpc_error(
                        req_msg_id,
                        400,
                        "CHAT_FORWARDS_RESTRICTED",
                    ));
                }
            }
            let (reply_to_msg_id, reply_to_top_id) = match &req.reply_to {
                Some(tl::enums::InputReplyTo::Message(m)) => {
                    (Some(m.reply_to_msg_id), m.top_msg_id.or(req.top_msg_id))
                }
                _ => (None, req.top_msg_id),
            };
            let count = req.id.len().max(1);
            let mut new_ids = Vec::with_capacity(count);
            for _ in 0..count {
                new_ids.push(shared.next_sent_msg_id.fetch_add(1, Ordering::Relaxed) as i32);
            }
            shared.sent_records.lock().await.push(MockSentRecord {
                constructor_id: cid,
                rpc_name: "messages.forwardMessages".to_string(),
                msg_id: new_ids.first().copied(),
                msg_ids: new_ids.clone(),
                from_peer_kind: Some(from_peer_kind.to_string()),
                from_peer_id,
                to_peer_kind: Some(to_peer_kind.to_string()),
                to_peer_id,
                reply_to_msg_id,
                reply_to_top_id,
                has_reply_to: req.reply_to.is_some() || req.top_msg_id.is_some(),
                silent: req.silent,
                drop_author: req.drop_author,
                drop_media_captions: req.drop_media_captions,
                forwarded_msg_ids: req.id.clone(),
                ..MockSentRecord::default()
            });
            RpcDispatchOutcome::Reply(encode_rpc_result(
                req_msg_id,
                &mock_multi_sent_updates(&new_ids).to_bytes(),
            ))
        }
        tl::functions::upload::GetFile::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::upload::GetFile::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            metrics.get_file_offsets.lock().await.push(req.offset);
            handle_get_file(dc_id, req_msg_id, req, shared).await
        }
        tl::functions::upload::GetCdnFile::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::upload::GetCdnFile::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            RpcDispatchOutcome::Reply(handle_get_cdn_file(req_msg_id, req, shared).await)
        }
        tl::functions::upload::ReuploadCdnFile::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::upload::ReuploadCdnFile::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            shared
                .faults
                .update(|f| {
                    f.require_reupload_once = false;
                })
                .await;
            let custom = shared.faults.snapshot().await.custom_cdn_hashes;
            let hashes = if let Some(custom_entries) = custom {
                custom_entries
                    .into_iter()
                    .map(|h| {
                        tl::enums::FileHash::Hash(tl::types::FileHash {
                            offset: h.offset as i64,
                            limit: h.limit,
                            hash: h.hash.to_vec(),
                        })
                    })
                    .collect()
            } else {
                build_cdn_hashes_for_token(&req.file_token, shared).await
            };
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &hashes.to_bytes()))
        }
        tl::functions::upload::GetCdnFileHashes::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::upload::GetCdnFileHashes::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
            metrics
                .get_cdn_file_hashes_offsets
                .lock()
                .await
                .push(req.offset);
            let (omit, max_blocks, omit_from, custom) = {
                let faults = shared.faults.snapshot().await;
                (
                    faults.omit_cdn_hashes,
                    faults.partial_cdn_hashes_max_blocks,
                    faults.omit_cdn_hashes_from_offset,
                    faults.custom_cdn_hashes,
                )
            };
            let hashes = if omit || omit_from.is_some_and(|off| req.offset >= off) {
                Vec::new()
            } else if let Some(custom_entries) = custom {
                custom_entries
                    .into_iter()
                    .filter(|h| (h.offset as i64) >= req.offset)
                    .map(|h| {
                        tl::enums::FileHash::Hash(tl::types::FileHash {
                            offset: h.offset as i64,
                            limit: h.limit,
                            hash: h.hash.to_vec(),
                        })
                    })
                    .collect()
            } else {
                let mut all = build_cdn_hashes_for_token(&req.file_token, shared).await;
                if let Some(cap) = max_blocks {
                    all.retain(|tl::enums::FileHash::Hash(h)| h.offset >= req.offset);
                    all.truncate(cap);
                }
                all
            };
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &hashes.to_bytes()))
        }
        tl::functions::upload::SaveFilePart::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::upload::SaveFilePart::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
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
            let in_flight = metrics.in_flight_uploads.fetch_add(1, Ordering::AcqRel) + 1;
            update_max(&metrics.max_concurrent_uploads, in_flight);
            if let Some(delay) = shared.faults.snapshot().await.upload_delay {
                tokio::time::sleep(delay).await;
            }
            shared
                .uploaded_parts
                .lock()
                .await
                .entry(req.file_id)
                .or_default()
                .insert(req.file_part, req.bytes);
            metrics.in_flight_uploads.fetch_sub(1, Ordering::AcqRel);
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &true.to_bytes()))
        }
        tl::functions::upload::SaveBigFilePart::CONSTRUCTOR_ID => {
            let Ok(req) = tl::functions::upload::SaveBigFilePart::deserialize(&mut cur) else {
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
            };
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
            let in_flight = metrics.in_flight_uploads.fetch_add(1, Ordering::AcqRel) + 1;
            update_max(&metrics.max_concurrent_uploads, in_flight);
            if let Some(delay) = shared.faults.snapshot().await.upload_delay {
                tokio::time::sleep(delay).await;
            }
            shared
                .uploaded_parts
                .lock()
                .await
                .entry(req.file_id)
                .or_default()
                .insert(req.file_part, req.bytes);
            shared
                .uploaded_big_flags
                .lock()
                .await
                .insert(req.file_id, true);
            metrics.in_flight_uploads.fetch_sub(1, Ordering::AcqRel);
            RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &true.to_bytes()))
        }
        _ => RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "UNSUPPORTED_MOCK_RPC")),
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
                // Skip flags, api_id, 5 strings, optional proxy/params manually by parsing header fields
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
                // gzip_packed#3072cfa1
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

async fn handle_get_file(
    dc_id: i32,
    req_msg_id: i64,
    req: tl::functions::upload::GetFile,
    shared: &Arc<MockClusterShared>,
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
        let expired = {
            let mut faults = shared.faults.inner.lock().await;
            if let Some((secs, premium)) = faults.next_flood_wait.take() {
                let msg = if premium {
                    format!("FLOOD_PREMIUM_WAIT_{secs}")
                } else {
                    format!("FLOOD_WAIT_{secs}")
                };
                return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 420, &msg));
            }
            faults.expired_peer_photos.contains(&pp.photo_id)
        };
        if expired {
            return RpcDispatchOutcome::Reply(encode_rpc_error(
                req_msg_id,
                400,
                "FILE_REFERENCE_EXPIRED",
            ));
        }
        let photos = shared.peer_photos.read().await;
        let Some(data) = photos.get(&pp.photo_id) else {
            return RpcDispatchOutcome::Reply(encode_rpc_error(
                req_msg_id,
                404,
                "LOCATION_INVALID",
            ));
        };
        let start = req.offset.max(0) as usize;
        let slice = if start >= data.len() {
            Vec::new()
        } else {
            let end = (start + req.limit.max(0) as usize).min(data.len());
            data[start..end].to_vec()
        };
        let res = tl::enums::upload::File::File(tl::types::upload::File {
            r#type: tl::enums::storage::FileType::FileJpeg,
            mtime: 1_700_000_000,
            bytes: slice,
        });
        return RpcDispatchOutcome::Reply(encode_rpc_result(req_msg_id, &res.to_bytes()));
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

    // Check injected one-shot flood wait or fault rules
    let delay = {
        let mut faults = shared.faults.inner.lock().await;
        if let Some((secs, premium)) = faults.next_flood_wait.take() {
            let msg = if premium {
                format!("FLOOD_PREMIUM_WAIT_{secs}")
            } else {
                format!("FLOOD_WAIT_{secs}")
            };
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
        if req.cdn_supported && cdn_enabled {
            let tokens = shared.cdn_tokens.read().await;
            if let Some((token_key, mock)) = tokens.iter().find(|(_, m)| m.file_id == file_id) {
                let hashes = if faults.omit_cdn_hashes {
                    Vec::new()
                } else if let Some(ref custom) = faults.custom_cdn_hashes {
                    custom.clone()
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
                    if mock.corrupt_hash || file_meta.as_ref().is_some_and(|m| m.cdn_corrupt_hash) {
                        for h in &mut all {
                            h.hash[0] ^= 0xff;
                        }
                    }
                    if let Some(cap) = faults.partial_cdn_hashes_max_blocks {
                        let start_block = (req.offset.max(0) as u64 / 131_072) * 131_072;
                        all.retain(|h| h.offset >= start_block);
                        all.truncate(cap);
                    }
                    all
                };
                let redirect =
                    tl::enums::upload::File::CdnRedirect(tl::types::upload::FileCdnRedirect {
                        dc_id: 203,
                        file_token: token_key.clone(),
                        encryption_key: mock.encryption_key.to_vec(),
                        encryption_iv: mock.encryption_iv.to_vec(),
                        file_hashes: hashes
                            .into_iter()
                            .map(|h| {
                                tl::enums::FileHash::Hash(tl::types::FileHash {
                                    offset: h.offset as i64,
                                    limit: h.limit,
                                    hash: h.hash.to_vec(),
                                })
                            })
                            .collect(),
                    });
                return RpcDispatchOutcome::Reply(encode_rpc_result(
                    req_msg_id,
                    &redirect.to_bytes(),
                ));
            }
        }
        faults.chunk_delay
    };

    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }

    let files = shared.files.read().await;
    let Some(data) = files.get(&file_id) else {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 404, "LOCATION_INVALID"));
    };
    let start = req.offset.max(0) as usize;
    let slice = if start >= data.len() {
        Vec::new()
    } else {
        let end = (start + req.limit.max(0) as usize).min(data.len());
        data[start..end].to_vec()
    };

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
    shared: &Arc<MockClusterShared>,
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
                request_token: mock.reupload_token,
            });
        return encode_rpc_result(req_msg_id, &res.to_bytes());
    }

    let files = shared.files.read().await;
    let Some(data) = files.get(&mock.file_id) else {
        return encode_rpc_error(req_msg_id, 404, "LOCATION_INVALID");
    };
    let start = req.offset.max(0) as usize;
    let mut chunk = if start >= data.len() {
        Vec::new()
    } else {
        let end = (start + req.limit.max(0) as usize).min(data.len());
        data[start..end].to_vec()
    };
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
    shared: &Arc<MockClusterShared>,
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
            tl::enums::FileHash::Hash(tl::types::FileHash {
                offset: h.offset as i64,
                limit: h.limit,
                hash: h.hash.to_vec(),
            })
        })
        .collect()
}

fn compute_file_hashes(data: &[u8]) -> Vec<FileHashEntry> {
    const HASH_BLOCK: usize = 131_072; // 128 KiB
    let mut out = Vec::new();
    for (idx, chunk) in data.chunks(HASH_BLOCK).enumerate() {
        let offset = (idx * HASH_BLOCK) as u64;
        let hash: [u8; 32] = Sha256::digest(chunk).into();
        out.push(FileHashEntry {
            offset,
            limit: chunk.len() as i32,
            hash,
        });
    }
    out
}

const LEGACY_CHANNELS_GET_FORUM_TOPICS_CID: u32 = 0x0de5_60d1;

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
        LEGACY_CHANNELS_GET_FORUM_TOPICS_CID => Cow::Borrowed("channels.getForumTopics"),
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

fn participant_bucket_for_filter(filter: &tl::enums::ChannelParticipantsFilter) -> &'static str {
    match filter {
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsAdmins => "admins",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsKicked(_) => "kicked",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsBanned(_) => "banned",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsBots => "bots",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsSearch(_) => "search",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsContacts(_) => "contacts",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsMentions(_) => "mentions",
        tl::enums::ChannelParticipantsFilter::ChannelParticipantsRecent => "recent",
    }
}

async fn refresh_expired_file_refs(shared: &Arc<MockClusterShared>) {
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

async fn handle_forum_topics_query(
    peer_id: i64,
    q: Option<&str>,
    topic_ids: Option<&HashSet<i32>>,
    offset_topic: i32,
    limit: i32,
    shared: &Arc<MockClusterShared>,
) -> tl::enums::messages::ForumTopics {
    let topics_map = shared.forum_topics.read().await;
    let mut list = topics_map.get(&peer_id).cloned().unwrap_or_default();
    drop(topics_map);

    list.sort_by_key(|b| std::cmp::Reverse(b.id));
    if let Some(ids) = topic_ids {
        list.retain(|t| ids.contains(&t.id));
    }
    if let Some(query) = q
        && !query.is_empty()
    {
        let ql = query.to_ascii_lowercase();
        list.retain(|t| t.title.to_ascii_lowercase().contains(&ql));
    }
    let total = list.len();
    if offset_topic > 0 {
        list.retain(|t| t.id < offset_topic);
    }
    let eff_limit = if limit > 0 { limit as usize } else { 100 };
    list.truncate(eff_limit);

    let topics: Vec<tl::enums::ForumTopic> = list
        .into_iter()
        .map(|t| {
            tl::enums::ForumTopic::Topic(tl::types::ForumTopic {
                my: false,
                closed: t.closed,
                pinned: t.pinned,
                short: false,
                hidden: t.hidden,
                title_missing: false,
                id: t.id,
                date: t.date,
                peer: tl::enums::Peer::Channel(tl::types::PeerChannel {
                    channel_id: peer_id,
                }),
                title: t.title,
                icon_color: 0,
                icon_emoji_id: None,
                top_message: t.top_message,
                read_inbox_max_id: 0,
                read_outbox_max_id: 0,
                unread_count: 0,
                unread_mentions_count: 0,
                unread_reactions_count: 0,
                unread_poll_votes_count: 0,
                from_id: tl::enums::Peer::Channel(tl::types::PeerChannel {
                    channel_id: peer_id,
                }),
                notify_settings: empty_notify_settings(),
                draft: None,
            })
        })
        .collect();

    let chats = shared
        .channels
        .read()
        .await
        .get(&peer_id)
        .map(|c| vec![build_tl_channel(c)])
        .unwrap_or_default();

    tl::enums::messages::ForumTopics::Topics(tl::types::messages::ForumTopics {
        order_by_create_date: false,
        count: total as i32,
        topics,
        messages: Vec::new(),
        chats,
        users: Vec::new(),
        pts: 1,
    })
}

async fn build_mock_messages_for_peer(
    peer_id: i64,
    input_ids: &[tl::enums::InputMessage],
    shared: &Arc<MockClusterShared>,
) -> (
    Vec<tl::enums::Message>,
    Vec<tl::enums::Chat>,
    Vec<tl::enums::User>,
) {
    let map = shared.messages.read().await;
    let extras = shared.message_extras.read().await;
    let specs: Vec<MockMessageSpec> = input_ids
        .iter()
        .filter_map(|im| match im {
            tl::enums::InputMessage::Id(m) => map.get(&(peer_id, m.id)).cloned(),
            tl::enums::InputMessage::ReplyTo(m) => map
                .values()
                .find(|s| {
                    s.peer_id == peer_id
                        && extras
                            .get(&(s.peer_id, s.id))
                            .is_some_and(|e| e.reply_to_msg_id == Some(m.id))
                })
                .or_else(|| map.get(&(peer_id, m.id)))
                .cloned(),
            _ => None,
        })
        .collect();
    drop(extras);
    drop(map);
    render_mock_messages_with_peers(&specs, shared).await
}

async fn build_mock_messages_any_peer(
    input_ids: &[tl::enums::InputMessage],
    shared: &Arc<MockClusterShared>,
) -> (
    Vec<tl::enums::Message>,
    Vec<tl::enums::Chat>,
    Vec<tl::enums::User>,
) {
    let map = shared.messages.read().await;
    let extras = shared.message_extras.read().await;
    let specs: Vec<MockMessageSpec> = input_ids
        .iter()
        .filter_map(|im| match im {
            tl::enums::InputMessage::Id(m) => map.values().find(|s| s.id == m.id).cloned(),
            tl::enums::InputMessage::ReplyTo(m) => map
                .values()
                .find(|s| {
                    extras
                        .get(&(s.peer_id, s.id))
                        .is_some_and(|e| e.reply_to_msg_id == Some(m.id))
                })
                .or_else(|| map.values().find(|s| s.id == m.id))
                .cloned(),
            _ => None,
        })
        .collect();
    drop(extras);
    drop(map);
    render_mock_messages_with_peers(&specs, shared).await
}

#[allow(clippy::too_many_arguments)]
async fn query_mock_history(
    peer_id: Option<i64>,
    reply_thread_id: Option<i32>,
    offset_id: i32,
    offset_date: i32,
    add_offset: i32,
    limit: i32,
    max_id: i32,
    min_id: i32,
    shared: &Arc<MockClusterShared>,
) -> (
    Vec<tl::enums::Message>,
    usize,
    Vec<tl::enums::Chat>,
    Vec<tl::enums::User>,
) {
    let map = shared.messages.read().await;
    let extras = shared.message_extras.read().await;
    let mut specs: Vec<MockMessageSpec> = map
        .values()
        .filter(|spec| {
            if let Some(pid) = peer_id
                && spec.peer_id != pid
            {
                return false;
            }
            let ex = extras.get(&(spec.peer_id, spec.id));
            if let Some(tid) = reply_thread_id {
                let matches_reply = ex.is_some_and(|e| {
                    e.reply_to_top_id == Some(tid) || e.reply_to_msg_id == Some(tid)
                });
                if !matches_reply {
                    return false;
                }
            }
            let date = ex.and_then(|e| e.date).unwrap_or(1_700_000_000);
            if offset_id > 0 && spec.id >= offset_id {
                return false;
            }
            if offset_date > 0 && date >= offset_date {
                return false;
            }
            if max_id > 0 && spec.id >= max_id {
                return false;
            }
            if min_id > 0 && spec.id <= min_id {
                return false;
            }
            true
        })
        .cloned()
        .collect();
    drop(extras);
    drop(map);

    specs.sort_by_key(|b| std::cmp::Reverse(b.id));
    let total = specs.len();
    let skip = add_offset.max(0) as usize;
    let take = if limit > 0 { limit as usize } else { 100 };
    let sliced: Vec<MockMessageSpec> = specs.into_iter().skip(skip).take(take).collect();
    let (msgs, chats, users) = render_mock_messages_with_peers(&sliced, shared).await;
    (msgs, total, chats, users)
}

async fn render_mock_messages_with_peers(
    specs: &[MockMessageSpec],
    shared: &Arc<MockClusterShared>,
) -> (
    Vec<tl::enums::Message>,
    Vec<tl::enums::Chat>,
    Vec<tl::enums::User>,
) {
    let files = shared.files.read().await;
    let per_file_meta = shared.per_file_meta.read().await;
    let extras = shared.message_extras.read().await;
    let fresh_ref = shared.fresh_file_ref.read().await.clone();
    let channels = shared.channels.read().await;
    let forbidden_channels = shared.forbidden_channels.read().await;
    let chats_map = shared.chats.read().await;
    let users_map = shared.users.read().await;
    let bot_ids = shared.bot_user_ids.read().await;
    let self_ids = shared.user_is_self_ids.read().await;
    let self_uid = shared.auth_cfg.read().await.user_id;

    let mut seen_chats = HashSet::new();
    let mut seen_users = HashSet::new();
    let mut tl_chats = Vec::new();
    let mut tl_users = Vec::new();

    let messages = specs
        .iter()
        .map(|spec| {
            let ex = extras
                .get(&(spec.peer_id, spec.id))
                .cloned()
                .unwrap_or_default();
            let date = ex.date.unwrap_or(1_700_000_000);
            let from_id = ex.from_id.map(|uid| {
                if seen_users.insert(uid)
                    && let Some(u) = users_map.get(&uid)
                {
                    tl_users.push(build_tl_user_with(
                        u,
                        self_ids.contains(&uid),
                        bot_ids.contains(&uid),
                    ));
                }
                tl::enums::Peer::User(tl::types::PeerUser { user_id: uid })
            });

            let (peer_id, is_post) = if let Some(ch) = channels.get(&spec.peer_id) {
                if seen_chats.insert(ch.id) {
                    tl_chats.push(build_tl_channel(ch));
                }
                (
                    tl::enums::Peer::Channel(tl::types::PeerChannel {
                        channel_id: spec.peer_id,
                    }),
                    ch.broadcast,
                )
            } else if let Some(title) = forbidden_channels.get(&spec.peer_id) {
                if seen_chats.insert(spec.peer_id) {
                    tl_chats.push(tl::enums::Chat::ChannelForbidden(
                        tl::types::ChannelForbidden {
                            broadcast: true,
                            megagroup: false,
                            monoforum: false,
                            id: spec.peer_id,
                            access_hash: 0,
                            title: title.clone(),
                            until_date: None,
                        },
                    ));
                }
                (
                    tl::enums::Peer::Channel(tl::types::PeerChannel {
                        channel_id: spec.peer_id,
                    }),
                    true,
                )
            } else if let Some(ch) = chats_map.get(&spec.peer_id) {
                if seen_chats.insert(ch.id) {
                    tl_chats.push(build_tl_chat(ch));
                }
                (
                    tl::enums::Peer::Chat(tl::types::PeerChat {
                        chat_id: spec.peer_id,
                    }),
                    false,
                )
            } else if users_map.contains_key(&spec.peer_id) || spec.peer_id == self_uid {
                if seen_users.insert(spec.peer_id)
                    && let Some(u) = users_map.get(&spec.peer_id)
                {
                    tl_users.push(build_tl_user_with(
                        u,
                        self_ids.contains(&spec.peer_id),
                        bot_ids.contains(&spec.peer_id),
                    ));
                }
                (
                    tl::enums::Peer::User(tl::types::PeerUser {
                        user_id: spec.peer_id,
                    }),
                    false,
                )
            } else {
                (
                    tl::enums::Peer::Channel(tl::types::PeerChannel {
                        channel_id: spec.peer_id,
                    }),
                    true,
                )
            };

            let reply_to = if ex.reply_to_msg_id.is_some() || ex.reply_to_top_id.is_some() {
                Some(tl::enums::MessageReplyHeader::Header(
                    tl::types::MessageReplyHeader {
                        reply_to_scheduled: false,
                        forum_topic: ex.forum_topic || ex.reply_to_top_id.is_some(),
                        quote: false,
                        reply_to_ephemeral: false,
                        reply_to_msg_id: ex.reply_to_msg_id,
                        reply_to_peer_id: None,
                        reply_from: None,
                        reply_media: None,
                        reply_to_top_id: ex.reply_to_top_id,
                        quote_text: None,
                        quote_entities: None,
                        quote_offset: None,
                        todo_item_id: None,
                        poll_option: None,
                        quote_rich: None,
                    },
                ))
            } else {
                None
            };
            if ex.service {
                return tl::enums::Message::Service(tl::types::MessageService {
                    out: false,
                    mentioned: false,
                    media_unread: false,
                    reactions_are_possible: false,
                    silent: false,
                    post: false,
                    legacy: false,
                    id: spec.id,
                    from_id,
                    peer_id,
                    saved_peer_id: None,
                    reply_to,
                    date,
                    action: tl::enums::MessageAction::Empty,
                    reactions: None,
                    ttl_period: None,
                });
            }

            let effective_file_ref = per_file_meta
                .get(&spec.file_id)
                .and_then(|m| m.file_ref.clone())
                .unwrap_or_else(|| fresh_ref.clone());
            let effective_dc_id = per_file_meta
                .get(&spec.file_id)
                .and_then(|m| m.dc_id)
                .unwrap_or(spec.dc_id);

            let media = if !ex.has_media {
                None
            } else if ex.is_photo {
                let file_size = files
                    .get(&spec.file_id)
                    .map(|v| v.len() as i32)
                    .unwrap_or(1024);
                let photo = tl::enums::Photo::Photo(tl::types::Photo {
                    has_stickers: false,
                    id: spec.file_id,
                    access_hash: spec.file_id * 111,
                    file_reference: effective_file_ref,
                    date,
                    sizes: vec![tl::enums::PhotoSize::Size(tl::types::PhotoSize {
                        r#type: "w".to_string(),
                        w: 800,
                        h: 600,
                        size: file_size,
                    })],
                    video_sizes: None,
                    dc_id: effective_dc_id,
                });
                Some(tl::enums::MessageMedia::Photo(
                    tl::types::MessageMediaPhoto {
                        live_photo: false,
                        spoiler: false,
                        photo: Some(photo),
                        ttl_seconds: None,
                        video: None,
                    },
                ))
            } else {
                let file_size = files
                    .get(&spec.file_id)
                    .map(|v| v.len() as i64)
                    .unwrap_or(524_288);
                let mime_type = ex
                    .mime_type
                    .clone()
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                let doc = tl::enums::Document::Document(tl::types::Document {
                    id: spec.file_id,
                    access_hash: spec.file_id * 111,
                    file_reference: effective_file_ref,
                    date,
                    mime_type,
                    size: file_size,
                    thumbs: None,
                    video_thumbs: None,
                    dc_id: effective_dc_id,
                    attributes: vec![tl::enums::DocumentAttribute::Filename(
                        tl::types::DocumentAttributeFilename {
                            file_name: spec.file_name.clone(),
                        },
                    )],
                });
                Some(tl::enums::MessageMedia::Document(
                    tl::types::MessageMediaDocument {
                        nopremium: false,
                        spoiler: false,
                        video: false,
                        round: false,
                        voice: false,
                        document: Some(doc),
                        alt_documents: None,
                        video_cover: None,
                        video_timestamp: None,
                        ttl_seconds: None,
                    },
                ))
            };

            tl::enums::Message::Message(tl::types::Message {
                out: false,
                mentioned: false,
                media_unread: false,
                silent: false,
                post: is_post,
                from_scheduled: false,
                legacy: false,
                edit_hide: false,
                pinned: false,
                noforwards: ex.noforwards,
                invert_media: false,
                offline: false,
                video_processing_pending: false,
                paid_suggested_post_stars: false,
                paid_suggested_post_ton: false,
                id: spec.id,
                from_id,
                from_boosts_applied: None,
                from_rank: None,
                peer_id,
                saved_peer_id: None,
                fwd_from: None,
                via_bot_id: None,
                via_business_bot_id: None,
                guestchat_via_from: None,
                reply_to,
                date,
                message: spec.text.clone(),
                media,
                reply_markup: None,
                entities: None,
                views: ex.views,
                forwards: ex.forwards,
                replies: None,
                edit_date: None,
                post_author: None,
                grouped_id: spec.grouped_id,
                reactions: None,
                restriction_reason: None,
                ttl_period: None,
                quick_reply_shortcut_id: None,
                effect: None,
                factcheck: None,
                report_delivery_until_date: None,
                paid_message_stars: None,
                suggested_post: None,
                schedule_repeat_period: None,
                summary_from_language: None,
                rich_message: None,
            })
        })
        .collect();

    (messages, tl_chats, tl_users)
}

fn empty_notify_settings() -> tl::enums::PeerNotifySettings {
    tl::enums::PeerNotifySettings::Settings(tl::types::PeerNotifySettings {
        show_previews: None,
        silent: None,
        mute_until: None,
        ios_sound: None,
        android_sound: None,
        other_sound: None,
        stories_muted: None,
        stories_hide_sender: None,
        stories_ios_sound: None,
        stories_android_sound: None,
        stories_other_sound: None,
    })
}

fn extract_input_peer_id_with_self(peer: &tl::enums::InputPeer, self_uid: i64) -> Option<i64> {
    match peer {
        tl::enums::InputPeer::User(u) => Some(u.user_id),
        tl::enums::InputPeer::Chat(c) => Some(c.chat_id),
        tl::enums::InputPeer::Channel(c) => Some(c.channel_id),
        tl::enums::InputPeer::UserFromMessage(u) => Some(u.user_id),
        tl::enums::InputPeer::ChannelFromMessage(c) => Some(c.channel_id),
        tl::enums::InputPeer::PeerSelf => Some(self_uid),
        tl::enums::InputPeer::Empty => None,
    }
}

fn extract_input_peer_kind_and_id(
    peer: &tl::enums::InputPeer,
    self_uid: i64,
) -> (&'static str, Option<i64>) {
    match peer {
        tl::enums::InputPeer::User(u) => ("user", Some(u.user_id)),
        tl::enums::InputPeer::Chat(c) => ("chat", Some(c.chat_id)),
        tl::enums::InputPeer::Channel(c) => ("channel", Some(c.channel_id)),
        tl::enums::InputPeer::UserFromMessage(u) => ("user", Some(u.user_id)),
        tl::enums::InputPeer::ChannelFromMessage(c) => ("channel", Some(c.channel_id)),
        tl::enums::InputPeer::PeerSelf => ("self", Some(self_uid)),
        tl::enums::InputPeer::Empty => ("empty", None),
    }
}

fn convert_tl_entities(entities: Option<&[tl::enums::MessageEntity]>) -> Vec<MockSentEntity> {
    let Some(list) = entities else {
        return Vec::new();
    };
    list.iter()
        .map(|ent| {
            let mut url = None;
            let mut language = None;
            let mut user_id = None;
            let mut collapsed = None;
            let kind = match ent {
                tl::enums::MessageEntity::Unknown(_) => "unknown",
                tl::enums::MessageEntity::Mention(_) => "mention",
                tl::enums::MessageEntity::Hashtag(_) => "hashtag",
                tl::enums::MessageEntity::BotCommand(_) => "bot_command",
                tl::enums::MessageEntity::Url(_) => "url",
                tl::enums::MessageEntity::Email(_) => "email",
                tl::enums::MessageEntity::Bold(_) => "bold",
                tl::enums::MessageEntity::Italic(_) => "italic",
                tl::enums::MessageEntity::Code(_) => "code",
                tl::enums::MessageEntity::Pre(p) => {
                    language = Some(p.language.clone());
                    "pre"
                }
                tl::enums::MessageEntity::TextUrl(u) => {
                    url = Some(u.url.clone());
                    "text_url"
                }
                tl::enums::MessageEntity::MentionName(m) => {
                    user_id = Some(m.user_id);
                    "mention_name"
                }
                tl::enums::MessageEntity::InputMessageEntityMentionName(_) => "mention_name",
                tl::enums::MessageEntity::Phone(_) => "phone",
                tl::enums::MessageEntity::Cashtag(_) => "cashtag",
                tl::enums::MessageEntity::Underline(_) => "underline",
                tl::enums::MessageEntity::Strike(_) => "strike",
                tl::enums::MessageEntity::BankCard(_) => "bank_card",
                tl::enums::MessageEntity::Spoiler(_) => "spoiler",
                tl::enums::MessageEntity::CustomEmoji(_) => "custom_emoji",
                tl::enums::MessageEntity::Blockquote(b) => {
                    collapsed = Some(b.collapsed);
                    "blockquote"
                }
                tl::enums::MessageEntity::FormattedDate(_) => "formatted_date",
                tl::enums::MessageEntity::DiffInsert(_) => "diff_insert",
                tl::enums::MessageEntity::DiffReplace(_) => "diff_replace",
                tl::enums::MessageEntity::DiffDelete(_) => "diff_delete",
                tl::enums::MessageEntity::TonAddress(_) => "ton_address",
            };
            MockSentEntity {
                kind: kind.to_string(),
                offset: ent.offset(),
                length: ent.length(),
                url,
                language,
                user_id,
                collapsed,
            }
        })
        .collect()
}

fn inspect_tl_input_media_kind(media: &tl::enums::InputMedia) -> &'static str {
    match media {
        tl::enums::InputMedia::Empty => "empty",
        tl::enums::InputMedia::UploadedPhoto(_) | tl::enums::InputMedia::Photo(_) => "photo",
        tl::enums::InputMedia::UploadedDocument(_) | tl::enums::InputMedia::Document(_) => {
            "document"
        }
        _ => "unknown",
    }
}

fn inspect_tl_input_media(media: &tl::enums::InputMedia) -> (bool, bool, bool, bool, bool, bool) {
    match media {
        tl::enums::InputMedia::UploadedPhoto(_) => (false, false, false, false, false, false),
        tl::enums::InputMedia::UploadedDocument(doc) => {
            let has_thumb = doc.thumb.is_some();
            let mut has_video_meta = false;
            let mut has_audio_meta = false;
            for attr in &doc.attributes {
                match attr {
                    tl::enums::DocumentAttribute::Video(_) => has_video_meta = true,
                    tl::enums::DocumentAttribute::Audio(_) => has_audio_meta = true,
                    _ => {}
                }
            }
            (
                has_thumb,
                doc.nosound_video,
                doc.force_file,
                has_video_meta,
                has_audio_meta,
                false,
            )
        }
        tl::enums::InputMedia::Photo(_) | tl::enums::InputMedia::Document(_) => {
            (false, false, false, false, false, true)
        }
        _ => (false, false, false, false, false, false),
    }
}

fn mock_multi_sent_updates(ids: &[i32]) -> tl::enums::Updates {
    let updates = ids
        .iter()
        .map(|&id| tl::enums::Update::MessageId(tl::types::UpdateMessageId { id, random_id: 0 }))
        .collect();
    tl::enums::Updates::Updates(tl::types::Updates {
        updates,
        users: Vec::new(),
        chats: Vec::new(),
        date: 1_700_000_000,
        seq: 1,
    })
}

async fn handle_get_dialogs(
    req: tl::functions::messages::GetDialogs,
    shared: &Arc<MockClusterShared>,
) -> tl::enums::messages::Dialogs {
    let channels = shared.channels.read().await;
    let unjoined = shared.unjoined_channels.read().await;
    let chats = shared.chats.read().await;
    let users = shared.users.read().await;
    let self_ids = shared.user_is_self_ids.read().await;
    let bot_ids = shared.bot_user_ids.read().await;
    let forbidden = shared.forbidden_channels.read().await;
    let msgs_map = shared.messages.read().await;
    let self_uid = shared.auth_cfg.read().await.user_id;

    #[derive(Clone)]
    enum EntryKind {
        Channel(MockChannelSpec),
        ForbiddenChannel(i64, String),
        Chat(MockChatSpec),
        User(MockUserSpec),
    }

    let mut entries: Vec<(i64, EntryKind)> = Vec::new();
    for (&id, c) in channels.iter() {
        if unjoined.contains(&id) {
            continue;
        }
        entries.push((id, EntryKind::Channel(c.clone())));
    }
    for (&id, title) in forbidden.iter() {
        entries.push((id, EntryKind::ForbiddenChannel(id, title.clone())));
    }
    for (&id, c) in chats.iter() {
        entries.push((id, EntryKind::Chat(c.clone())));
    }
    for (&id, u) in users.iter() {
        if self_ids.contains(&id) {
            continue;
        }
        entries.push((id, EntryKind::User(u.clone())));
    }
    entries.sort_by_key(|(id, _)| *id);

    let total = entries.len();
    let offset_peer_id = extract_input_peer_id_with_self(&req.offset_peer, self_uid);
    let start_idx = if let Some(pid) = offset_peer_id {
        entries
            .iter()
            .position(|(id, _)| *id == pid)
            .map_or(0, |pos| pos + 1)
    } else {
        0
    };
    let limit = if req.limit > 0 {
        req.limit as usize
    } else {
        100
    };

    let mut dialogs = Vec::new();
    let mut tl_chats = Vec::new();
    let mut tl_users = Vec::new();
    let mut tl_messages = Vec::new();

    for (peer_id, kind) in entries.into_iter().skip(start_idx).take(limit) {
        let top_msg = msgs_map
            .values()
            .filter(|m| m.peer_id == peer_id)
            .map(|m| m.id)
            .max()
            .unwrap_or(1);

        let tl_peer = match kind {
            EntryKind::Channel(c) => {
                tl_chats.push(build_tl_channel(&c));
                tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: c.id })
            }
            EntryKind::ForbiddenChannel(id, title) => {
                tl_chats.push(tl::enums::Chat::ChannelForbidden(
                    tl::types::ChannelForbidden {
                        broadcast: true,
                        megagroup: false,
                        monoforum: false,
                        id,
                        access_hash: 0,
                        title,
                        until_date: None,
                    },
                ));
                tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: id })
            }
            EntryKind::Chat(c) => {
                tl_chats.push(build_tl_chat(&c));
                tl::enums::Peer::Chat(tl::types::PeerChat { chat_id: c.id })
            }
            EntryKind::User(u) => {
                tl_users.push(build_tl_user_with(&u, false, bot_ids.contains(&u.id)));
                tl::enums::Peer::User(tl::types::PeerUser { user_id: u.id })
            }
        };

        dialogs.push(tl::enums::Dialog::Dialog(tl::types::Dialog {
            pinned: false,
            unread_mark: false,
            view_forum_as_messages: false,
            peer: tl_peer.clone(),
            top_message: top_msg,
            read_inbox_max_id: 0,
            read_outbox_max_id: 0,
            unread_count: 0,
            unread_mentions_count: 0,
            unread_reactions_count: 0,
            unread_poll_votes_count: 0,
            notify_settings: empty_notify_settings(),
            pts: None,
            draft: None,
            folder_id: None,
            ttl_period: None,
        }));

        tl_messages.push(tl::enums::Message::Message(tl::types::Message {
            out: false,
            mentioned: false,
            media_unread: false,
            silent: false,
            post: false,
            from_scheduled: false,
            legacy: false,
            edit_hide: false,
            pinned: false,
            noforwards: false,
            invert_media: false,
            offline: false,
            video_processing_pending: false,
            paid_suggested_post_stars: false,
            paid_suggested_post_ton: false,
            id: top_msg,
            from_id: None,
            from_boosts_applied: None,
            from_rank: None,
            peer_id: tl_peer,
            saved_peer_id: None,
            fwd_from: None,
            via_bot_id: None,
            via_business_bot_id: None,
            guestchat_via_from: None,
            reply_to: None,
            date: 1_700_000_000,
            message: String::new(),
            media: None,
            reply_markup: None,
            entities: None,
            views: None,
            forwards: None,
            replies: None,
            edit_date: None,
            post_author: None,
            grouped_id: None,
            reactions: None,
            restriction_reason: None,
            ttl_period: None,
            quick_reply_shortcut_id: None,
            effect: None,
            factcheck: None,
            report_delivery_until_date: None,
            paid_message_stars: None,
            suggested_post: None,
            schedule_repeat_period: None,
            summary_from_language: None,
            rich_message: None,
        }));
    }

    if total > limit || start_idx > 0 {
        tl::enums::messages::Dialogs::Slice(tl::types::messages::DialogsSlice {
            count: total as i32,
            dialogs,
            messages: tl_messages,
            chats: tl_chats,
            users: tl_users,
        })
    } else {
        tl::enums::messages::Dialogs::Dialogs(tl::types::messages::Dialogs {
            dialogs,
            messages: tl_messages,
            chats: tl_chats,
            users: tl_users,
        })
    }
}

fn build_mock_config(
    this_dc: i32,
    shared: &MockClusterShared,
    non_static: bool,
) -> tl::enums::Config {
    let dc_opt = |id: i32, addr: SocketAddr, media_only: bool, cdn: bool| {
        tl::enums::DcOption::Option(tl::types::DcOption {
            ipv6: false,
            media_only,
            tcpo_only: false,
            cdn,
            r#static: !non_static && !media_only && !cdn,
            this_port_only: false,
            id,
            ip_address: addr.ip().to_string(),
            port: i32::from(addr.port()),
            secret: None,
        })
    };

    tl::enums::Config::Config(tl::types::Config {
        default_p2p_contacts: false,
        preload_featured_stickers: false,
        revoke_pm_inbox: false,
        blocked_mode: false,
        force_try_ipv6: false,
        date: 1_700_000_000,
        expires: 1_700_086_400,
        test_mode: true,
        this_dc,
        dc_options: vec![
            dc_opt(1, shared.dc1_addr, false, false),
            dc_opt(1, shared.dc1_media_addr, true, false),
            dc_opt(2, shared.dc2_addr, false, false),
            dc_opt(2, shared.dc2_media_addr, true, false),
            dc_opt(4, shared.dc4_addr, false, false),
            dc_opt(4, shared.dc4_media_addr, true, false),
            dc_opt(203, shared.cdn203_addr, false, true),
        ],
        dc_txt_domain_name: "mock.tdl.local".to_string(),
        chat_size_max: 200,
        megagroup_size_max: 200_000,
        forwarded_count_max: 100,
        online_update_period_ms: 210_000,
        offline_blur_timeout_ms: 5_000,
        offline_idle_timeout_ms: 30_000,
        online_cloud_timeout_ms: 300_000,
        notify_cloud_delay_ms: 30_000,
        notify_default_delay_ms: 1_500,
        push_chat_period_ms: 60_000,
        push_chat_limit: 2,
        edit_time_limit: 172_800,
        revoke_time_limit: 2_147_483_647,
        revoke_pm_time_limit: 2_147_483_647,
        rating_e_decay: 2_419_200,
        stickers_recent_limit: 200,
        channels_read_media_period: 604_800,
        tmp_sessions: None,
        call_receive_timeout_ms: 20_000,
        call_ring_timeout_ms: 90_000,
        call_connect_timeout_ms: 30_000,
        call_packet_timeout_ms: 10_000,
        me_url_prefix: "https://t.me/".to_string(),
        autoupdate_url_prefix: None,
        gif_search_username: None,
        venue_search_username: None,
        img_search_username: None,
        static_maps_provider: None,
        caption_length_max: 1024,
        message_length_max: 4096,
        webfile_dc_id: 2,
        suggested_lang_code: None,
        lang_pack_version: None,
        base_lang_pack_version: None,
        reactions_default: None,
        autologin_token: None,
    })
}

fn mock_short_sent_updates(id: i32) -> tl::enums::Updates {
    tl::enums::Updates::UpdateShortSentMessage(tl::types::UpdateShortSentMessage {
        out: true,
        id,
        pts: 1,
        pts_count: 1,
        date: 1_700_000_000,
        media: None,
        entities: None,
        ttl_period: None,
    })
}

fn build_tl_user_with(spec: &MockUserSpec, is_self: bool, is_bot: bool) -> tl::enums::User {
    tl::enums::User::User(tl::types::User {
        is_self,
        contact: false,
        mutual_contact: false,
        deleted: false,
        bot: is_bot,
        bot_chat_history: false,
        bot_nochats: false,
        verified: false,
        restricted: false,
        min: false,
        bot_inline_geo: false,
        support: false,
        scam: false,
        apply_min_photo: false,
        fake: false,
        bot_attach_menu: false,
        premium: false,
        attach_menu_enabled: false,
        bot_can_edit: false,
        close_friend: false,
        stories_hidden: false,
        stories_unavailable: true,
        contact_require_premium: false,
        bot_business: false,
        bot_has_main_app: false,
        bot_forum_view: false,
        bot_forum_can_manage_topics: false,
        bot_can_manage_bots: false,
        bot_guestchat: false,
        bot_guard: false,
        bot_forum_sidebar: false,
        id: spec.id,
        access_hash: Some(spec.access_hash),
        first_name: spec.first_name.clone(),
        last_name: spec.last_name.clone(),
        username: spec.username.clone(),
        phone: spec.phone.clone(),
        photo: spec.photo_id.map(|(photo_id, dc_id)| {
            tl::enums::UserProfilePhoto::Photo(tl::types::UserProfilePhoto {
                has_video: false,
                personal: false,
                photo_id,
                stripped_thumb: None,
                dc_id,
            })
        }),
        status: None,
        bot_info_version: is_bot.then_some(1),
        restriction_reason: None,
        bot_inline_placeholder: None,
        lang_code: Some("en".to_string()),
        emoji_status: None,
        usernames: None,
        stories_max_id: None,
        color: None,
        profile_color: None,
        bot_active_users: None,
        bot_verification_icon: None,
        send_paid_messages_stars: None,
        linked_community_id: None,
    })
}

fn build_tl_chat(spec: &MockChatSpec) -> tl::enums::Chat {
    let photo = match spec.photo_id {
        Some((photo_id, dc_id)) => tl::enums::ChatPhoto::Photo(tl::types::ChatPhoto {
            has_video: false,
            photo_id,
            stripped_thumb: None,
            dc_id,
        }),
        None => tl::enums::ChatPhoto::Empty,
    };
    tl::enums::Chat::Chat(tl::types::Chat {
        creator: false,
        left: false,
        deactivated: false,
        call_active: false,
        call_not_empty: false,
        noforwards: spec.noforwards,
        id: spec.id,
        title: spec.title.clone(),
        photo,
        participants_count: 10,
        date: 1_700_000_000,
        version: 1,
        migrated_to: None,
        admin_rights: None,
        default_banned_rights: None,
    })
}

fn build_tl_channel(spec: &MockChannelSpec) -> tl::enums::Chat {
    let photo = match spec.photo_id {
        Some((photo_id, dc_id)) => tl::enums::ChatPhoto::Photo(tl::types::ChatPhoto {
            has_video: false,
            photo_id,
            stripped_thumb: None,
            dc_id,
        }),
        None => tl::enums::ChatPhoto::Empty,
    };
    tl::enums::Chat::Channel(tl::types::Channel {
        creator: false,
        left: false,
        broadcast: spec.broadcast,
        verified: false,
        megagroup: spec.megagroup,
        restricted: false,
        signatures: false,
        min: false,
        scam: false,
        has_link: false,
        has_geo: false,
        slowmode_enabled: false,
        call_active: false,
        call_not_empty: false,
        fake: false,
        gigagroup: false,
        noforwards: spec.noforwards,
        join_to_send: false,
        join_request: false,
        forum: spec.forum,
        stories_hidden: false,
        stories_hidden_min: false,
        stories_unavailable: true,
        signature_profiles: false,
        autotranslation: false,
        broadcast_messages_allowed: false,
        monoforum: false,
        forum_tabs: false,
        in_news: false,
        forum_sidebar: false,
        id: spec.id,
        access_hash: Some(spec.access_hash),
        title: spec.title.clone(),
        username: spec.username.clone(),
        photo,
        date: 1_700_000_000,
        restriction_reason: None,
        admin_rights: None,
        banned_rights: None,
        default_banned_rights: None,
        participants_count: Some(100),
        usernames: None,
        stories_max_id: None,
        color: None,
        profile_color: None,
        emoji_status: None,
        level: None,
        subscription_until_date: None,
        bot_verification_icon: None,
        send_paid_messages_stars: None,
        linked_monoforum_id: None,
        linked_community_id: None,
        pinned_msg_id: None,
    })
}

fn mock_authorization_with(cfg: &MockAuthConfig) -> tl::enums::auth::Authorization {
    tl::enums::auth::Authorization::Authorization(tl::types::auth::Authorization {
        setup_password_required: false,
        otherwise_relogin_days: None,
        tmp_sessions: None,
        future_auth_token: None,
        user: tl::enums::User::User(tl::types::User {
            is_self: true,
            contact: false,
            mutual_contact: false,
            deleted: false,
            bot: false,
            bot_chat_history: false,
            bot_nochats: false,
            verified: false,
            restricted: false,
            min: false,
            bot_inline_geo: false,
            support: false,
            scam: false,
            apply_min_photo: false,
            fake: false,
            bot_attach_menu: false,
            premium: false,
            attach_menu_enabled: false,
            bot_can_edit: false,
            close_friend: false,
            stories_hidden: false,
            stories_unavailable: true,
            contact_require_premium: false,
            bot_business: false,
            bot_has_main_app: false,
            bot_forum_view: false,
            bot_forum_can_manage_topics: false,
            bot_can_manage_bots: false,
            bot_guestchat: false,
            bot_guard: false,
            bot_forum_sidebar: false,
            id: cfg.user_id,
            access_hash: Some(999_999),
            first_name: cfg.first_name.clone(),
            last_name: cfg.last_name.clone(),
            username: cfg.username.clone(),
            phone: cfg.phone.clone(),
            photo: None,
            status: None,
            bot_info_version: None,
            restriction_reason: None,
            bot_inline_placeholder: None,
            lang_code: Some("en".to_string()),
            emoji_status: None,
            usernames: None,
            stories_max_id: None,
            color: None,
            profile_color: None,
            bot_active_users: None,
            bot_verification_icon: None,
            send_paid_messages_stars: None,
            linked_community_id: None,
        }),
    })
}

fn srp_sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

fn srp_pad256(data: &[u8]) -> [u8; 256] {
    let mut out = [0u8; 256];
    let len = data.len().min(256);
    out[256 - len..].copy_from_slice(&data[data.len() - len..]);
    out
}

fn srp_sh(data: &[u8], salt: &[u8]) -> [u8; 32] {
    srp_sha256(&[salt, data, salt])
}

fn srp_ph2(password: &[u8], salt1: &[u8], salt2: &[u8]) -> [u8; 32] {
    let h1 = srp_sh(&srp_sh(password, salt1), salt2);
    let mut dk = [0u8; 64];
    pbkdf2::pbkdf2::<Hmac<Sha512>>(&h1, salt1, 100_000, &mut dk).expect("pbkdf2 hmac sha512");
    srp_sh(&dk, salt2)
}

fn srp_compute_g_b(
    password: &[u8],
    salt1: &[u8],
    salt2: &[u8],
    p_bytes: &[u8],
    g_val: u32,
    b_secret: &[u8],
) -> Vec<u8> {
    let p = BigUint::from_bytes_be(p_bytes);
    let g = BigUint::from(g_val);
    let g_pad = srp_pad256(&[g_val as u8]);
    let k = BigUint::from_bytes_be(&srp_sha256(&[p_bytes, &g_pad]));
    let x = BigUint::from_bytes_be(&srp_ph2(password, salt1, salt2));
    let v = g.modpow(&x, &p);
    let b = BigUint::from_bytes_be(b_secret);
    let g_b = (k * v + g.modpow(&b, &p)) % &p;
    srp_pad256(&g_b.to_bytes_be()).to_vec()
}

#[allow(clippy::too_many_arguments)]
fn srp_verify_m1(
    password: &[u8],
    salt1: &[u8],
    salt2: &[u8],
    p_bytes: &[u8],
    g_val: u32,
    b_secret: &[u8],
    a_bytes: &[u8],
    m1_bytes: &[u8],
) -> bool {
    if a_bytes.is_empty() || a_bytes.len() > 256 || m1_bytes.len() != 32 {
        return false;
    }
    let p = BigUint::from_bytes_be(p_bytes);
    let a_big = BigUint::from_bytes_be(a_bytes);
    if a_big == BigUint::from(0u32) || a_big >= p {
        return false;
    }

    let g = BigUint::from(g_val);
    let g_pad = srp_pad256(&[g_val as u8]);
    let g_a_pad = srp_pad256(a_bytes);
    let g_b_vec = srp_compute_g_b(password, salt1, salt2, p_bytes, g_val, b_secret);
    let g_b_pad = srp_pad256(&g_b_vec);

    let u = BigUint::from_bytes_be(&srp_sha256(&[&g_a_pad, &g_b_pad]));
    let x = BigUint::from_bytes_be(&srp_ph2(password, salt1, salt2));
    let v = g.modpow(&x, &p);
    let b = BigUint::from_bytes_be(b_secret);

    let base = (a_big * v.modpow(&u, &p)) % &p;
    let s_b = base.modpow(&b, &p);
    let k_b = srp_sha256(&[&srp_pad256(&s_b.to_bytes_be())]);

    let h_p = srp_sha256(&[p_bytes]);
    let h_g = srp_sha256(&[&g_pad]);
    let mut p_xor_g = [0u8; 32];
    for (i, out) in p_xor_g.iter_mut().enumerate() {
        *out = h_p[i] ^ h_g[i];
    }
    let h_s1 = srp_sha256(&[salt1]);
    let h_s2 = srp_sha256(&[salt2]);
    let expected_m1 = srp_sha256(&[&p_xor_g, &h_s1, &h_s2, &g_a_pad, &g_b_pad, &k_b]);

    let mut diff = 0u8;
    for (x, y) in expected_m1.iter().zip(m1_bytes.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
