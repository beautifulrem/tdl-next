use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};

use grammers_crypto::AuthKey;
use tokio::sync::{Mutex, RwLock};

use tdl_protocol::{FileLocation, PeerIdKind};

use crate::crypto_server::TestRsaKeypair;

use super::faults::FaultScript;
use super::types::{
    CdnMockFile, MockAuthConfig, MockChannelSpec, MockChannelStateDto, MockChatSpec,
    MockClusterStateSnapshot, MockFileMeta, MockFileSeedOptions, MockForumTopicSpec,
    MockMessageExtras, MockMessageSpec, MockSelfUserDto, MockSentRecord, MockUserSpec,
};

/// Deterministic fixture value for the full signed 64-bit file ID range.
pub(super) const fn file_access_hash(file_id: i64) -> i64 {
    file_id.wrapping_mul(111)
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
    pub constructor_id: u32,
    pub takeout_id: Option<i64>,
}

/// Observed `upload.getFile` request and actual payload bytes served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GetFileRecord {
    pub offset: i64,
    pub limit: i32,
    pub served_len: usize,
}

impl GetFileRecord {
    pub(super) fn total_bytes(records: &[Self]) -> u64 {
        records.iter().map(|r| r.served_len as u64).sum()
    }
}

/// Point-in-time TCP & session metrics observed on a single mock DC endpoint.
#[derive(Debug, Clone, Default)]
pub struct TcpMetricsSnapshot {
    pub is_media_only: bool,
    pub max_concurrent_connections: usize,
    pub total_connections: usize,
    pub max_concurrent_uploads: usize,
    pub distinct_session_ids: HashSet<i64>,
    pub request_log: Vec<MockRequestRecord>,
    pub get_file_offsets: Vec<i64>,
    pub get_file_bytes_served: u64,
    pub get_file_records: Vec<GetFileRecord>,
    pub get_cdn_file_hashes_offsets: Vec<i64>,
}

#[derive(Debug)]
pub(super) struct DcMetricsInner {
    pub(super) is_media_only: bool,
    pub(super) active_connections: AtomicUsize,
    pub(super) max_concurrent_connections: AtomicUsize,
    pub(super) total_connections: AtomicUsize,
    pub(super) in_flight_uploads: AtomicUsize,
    pub(super) max_concurrent_uploads: AtomicUsize,
    pub(super) distinct_session_ids: Mutex<HashSet<i64>>,
    pub(super) request_log: Mutex<Vec<MockRequestRecord>>,
    pub(super) get_file_offsets: Mutex<Vec<i64>>,
    pub(super) get_file_records: Mutex<Vec<GetFileRecord>>,
    pub(super) get_cdn_file_hashes_offsets: Mutex<Vec<i64>>,
}

impl DcMetricsInner {
    pub(super) fn new(is_media_only: bool) -> Self {
        Self {
            is_media_only,
            active_connections: AtomicUsize::new(0),
            max_concurrent_connections: AtomicUsize::new(0),
            total_connections: AtomicUsize::new(0),
            in_flight_uploads: AtomicUsize::new(0),
            max_concurrent_uploads: AtomicUsize::new(0),
            distinct_session_ids: Mutex::new(HashSet::new()),
            request_log: Mutex::new(Vec::new()),
            get_file_offsets: Mutex::new(Vec::new()),
            get_file_records: Mutex::new(Vec::new()),
            get_cdn_file_hashes_offsets: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn on_connect(&self) {
        self.total_connections.fetch_add(1, Ordering::Relaxed);
        let active = self.active_connections.fetch_add(1, Ordering::AcqRel) + 1;
        self.max_concurrent_connections
            .fetch_max(active, Ordering::AcqRel);
    }

    pub(super) fn on_disconnect(&self) {
        self.active_connections.fetch_sub(1, Ordering::AcqRel);
    }

    pub(super) async fn snapshot(&self) -> TcpMetricsSnapshot {
        let get_file_records = self.get_file_records.lock().await.clone();
        TcpMetricsSnapshot {
            is_media_only: self.is_media_only,
            max_concurrent_connections: self.max_concurrent_connections.load(Ordering::Acquire),
            total_connections: self.total_connections.load(Ordering::Acquire),
            max_concurrent_uploads: self.max_concurrent_uploads.load(Ordering::Acquire),
            distinct_session_ids: self.distinct_session_ids.lock().await.clone(),
            request_log: self.request_log.lock().await.clone(),
            get_file_offsets: self.get_file_offsets.lock().await.clone(),
            get_file_bytes_served: GetFileRecord::total_bytes(&get_file_records),
            get_file_records,
            get_cdn_file_hashes_offsets: self.get_cdn_file_hashes_offsets.lock().await.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct UploadedMediaFlags {
    pub(super) has_thumb: bool,
    pub(super) nosound_video: bool,
    pub(super) force_file: bool,
    pub(super) has_video_meta: bool,
    pub(super) supports_streaming: bool,
    pub(super) has_audio_meta: bool,
    pub(super) audio_duration_secs: Option<i32>,
}

/// Explicit control-plane peers keep separate histories. Legacy fixtures
/// omit the kind and follow the registered peer type at query time.
#[derive(Clone)]
pub(crate) struct SeededMessage {
    pub kind: Option<PeerIdKind>,
    pub spec: MockMessageSpec,
    pub extras: MockMessageExtras,
}

type History = BTreeMap<i32, SeededMessage>;

#[derive(Default)]
pub(super) struct MessageStore {
    histories: HashMap<(Option<PeerIdKind>, i64), History>,
}

impl MessageStore {
    pub(super) fn insert(&mut self, message: SeededMessage, inferred: PeerIdKind) {
        // A generic and a typed seed for the same resolved message both
        // replace the old record, regardless of their arrival order.
        if message.kind.unwrap_or(inferred) == inferred {
            let other = message.kind.is_none().then_some(inferred);
            if let Some(rows) = self.histories.get_mut(&(other, message.spec.peer_id)) {
                rows.remove(&message.spec.id);
            }
        }
        self.histories
            .entry((message.kind, message.spec.peer_id))
            .or_default()
            .insert(message.spec.id, message);
    }

    pub(super) fn replace(
        &mut self,
        id: i64,
        kind: PeerIdKind,
        inferred: PeerIdKind,
        batch: Vec<SeededMessage>,
    ) {
        self.histories.remove(&(Some(kind), id));
        if kind == inferred {
            self.histories.remove(&(None, id));
        }
        for message in batch {
            self.insert(message, inferred);
        }
    }

    fn sources(&self, kind: PeerIdKind, id: i64, inferred: PeerIdKind) -> [Option<&History>; 2] {
        let explicit = self.histories.get(&(Some(kind), id));
        let legacy = if kind == inferred {
            self.histories.get(&(None, id))
        } else {
            None
        };
        [explicit, legacy]
    }

    pub(super) fn history(
        &self,
        kind: PeerIdKind,
        id: i64,
        inferred: PeerIdKind,
    ) -> impl Iterator<Item = &SeededMessage> {
        let [explicit, legacy] = self.sources(kind, id, inferred);
        explicit.into_iter().flat_map(History::values).chain(
            legacy
                .into_iter()
                .flat_map(History::values)
                .filter(move |m| !explicit.is_some_and(|rows| rows.contains_key(&m.spec.id))),
        )
    }

    pub(super) fn get(
        &self,
        kind: PeerIdKind,
        id: i64,
        inferred: PeerIdKind,
        message_id: i32,
    ) -> Option<&SeededMessage> {
        self.sources(kind, id, inferred)
            .into_iter()
            .flatten()
            .find_map(|rows| rows.get(&message_id))
    }

    pub(super) fn last_id(&self, kind: PeerIdKind, id: i64, inferred: PeerIdKind) -> Option<i32> {
        self.sources(kind, id, inferred)
            .into_iter()
            .flatten()
            .filter_map(|rows| rows.keys().next_back().copied())
            .max()
    }

    pub(super) fn account_histories<'a>(
        &'a self,
        non_channels: &'a HashSet<i64>,
    ) -> impl Iterator<Item = &'a History> {
        self.histories
            .iter()
            .filter_map(move |(&(kind, id), rows)| {
                let account_wide =
                    kind.map_or_else(|| non_channels.contains(&id), |k| k != PeerIdKind::Channel);
                account_wide.then_some(rows)
            })
    }
}

pub(super) struct MockClusterShared {
    pub(super) dc1_addr: SocketAddr,
    pub(super) dc1_media_addr: SocketAddr,
    pub(super) dc2_addr: SocketAddr,
    pub(super) dc2_media_addr: SocketAddr,
    pub(super) dc4_addr: SocketAddr,
    pub(super) dc4_media_addr: SocketAddr,
    pub(super) cdn203_addr: SocketAddr,
    pub(super) dc_auth_keys: HashMap<i32, AuthKey>,
    pub(super) dc_rsa_key: TestRsaKeypair,
    pub(super) dynamic_dc_auth_keys: RwLock<HashMap<(i32, i64), AuthKey>>,
    pub(super) global_auth_keys: RwLock<HashMap<i64, AuthKey>>,
    pub(super) cdn_rsa_key: TestRsaKeypair,
    pub(super) cdn_session_keys: RwLock<HashMap<i64, AuthKey>>,
    pub(super) files: RwLock<HashMap<i64, Vec<u8>>>,
    pub(super) per_file_meta: RwLock<HashMap<i64, MockFileMeta>>,
    pub(super) peer_photos: RwLock<HashMap<i64, Vec<u8>>>,
    pub(super) cdn_tokens: RwLock<HashMap<Vec<u8>, CdnMockFile>>,
    pub(super) messages: RwLock<MessageStore>,
    pub(super) users: RwLock<HashMap<i64, MockUserSpec>>,
    pub(super) bot_user_ids: RwLock<HashSet<i64>>,
    pub(super) user_is_self_ids: RwLock<HashSet<i64>>,
    pub(super) chats: RwLock<HashMap<i64, MockChatSpec>>,
    pub(super) channels: RwLock<HashMap<i64, MockChannelSpec>>,
    pub(super) unjoined_channels: RwLock<HashSet<i64>>,
    pub(super) forbidden_channels: RwLock<HashMap<i64, String>>,
    pub(super) channel_linked_chats: RwLock<HashMap<i64, i64>>,
    pub(super) forum_topics: RwLock<HashMap<i64, Vec<MockForumTopicSpec>>>,
    pub(super) channel_participants: RwLock<HashMap<(i64, String), Vec<i64>>>,
    /// An explicit `None` models Telegram withholding a basic group's member list.
    pub(super) chat_participants: RwLock<HashMap<i64, Option<Vec<i64>>>>,
    pub(super) blocked_peers: RwLock<Vec<(i32, i64)>>,
    pub(super) sent_records: Mutex<Vec<MockSentRecord>>,
    pub(super) uploaded_parts: Mutex<HashMap<i64, HashMap<i32, Vec<u8>>>>,
    pub(super) uploaded_big_flags: Mutex<HashMap<i64, bool>>,
    pub(super) next_uploaded_media_id: AtomicI64,
    pub(super) uploaded_media_flags: Mutex<HashMap<i64, UploadedMediaFlags>>,
    pub(super) exported_auths: Mutex<HashMap<i64, Vec<u8>>>,
    pub(super) fresh_file_ref: RwLock<Vec<u8>>,
    pub(super) faults: FaultScript,
    pub(super) auth_cfg: RwLock<MockAuthConfig>,
    pub(super) authorized_key_ids: RwLock<HashSet<i64>>,
    pub(super) qr_poll_counts: AtomicUsize,
    pub(super) takeout_counter: AtomicI64,
    /// Maps active `takeout_id -> owner_auth_key_id`.
    pub(super) active_takeouts: RwLock<HashMap<i64, i64>>,
    pub(super) next_sent_msg_id: AtomicI64,
    pub(super) audit_seq: AtomicU64,
    pub(super) audit_log: Mutex<Vec<MockAuditEntry>>,
}

impl MockClusterShared {
    #[expect(
        clippy::too_many_arguments,
        reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
    )]
    pub(super) fn new(
        dc1_addr: SocketAddr,
        dc1_media_addr: SocketAddr,
        dc2_addr: SocketAddr,
        dc2_media_addr: SocketAddr,
        dc4_addr: SocketAddr,
        dc4_media_addr: SocketAddr,
        cdn203_addr: SocketAddr,
        dc_auth_keys: HashMap<i32, AuthKey>,
        initial_authorized: HashSet<i64>,
        faults: FaultScript,
    ) -> Self {
        Self {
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
            messages: RwLock::new(MessageStore::default()),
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
            next_uploaded_media_id: AtomicI64::new(9_000_000_002),
            uploaded_media_flags: Mutex::new(HashMap::new()),
            exported_auths: Mutex::new(HashMap::new()),
            fresh_file_ref: RwLock::new(vec![0xaa, 0xbb, 0xcc, 0xdd]),
            faults,
            auth_cfg: RwLock::new(MockAuthConfig::default()),
            authorized_key_ids: RwLock::new(initial_authorized),
            qr_poll_counts: AtomicUsize::new(0),
            takeout_counter: AtomicI64::new(9000),
            active_takeouts: RwLock::new(HashMap::new()),
            next_sent_msg_id: AtomicI64::new(5000),
            audit_seq: AtomicU64::new(1),
            audit_log: Mutex::new(Vec::new()),
        }
    }

    pub(super) async fn seed_user_with_flags(
        &self,
        spec: MockUserSpec,
        is_bot: bool,
        is_self: bool,
    ) {
        let id = spec.id;
        self.users.write().await.insert(id, spec);
        {
            let mut bots = self.bot_user_ids.write().await;
            if is_bot {
                bots.insert(id);
            } else {
                bots.remove(&id);
            }
        }
        {
            let mut self_ids = self.user_is_self_ids.write().await;
            if is_self {
                self_ids.insert(id);
            } else {
                self_ids.remove(&id);
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
    )]
    pub(super) async fn upsert_participant_user(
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
            let mut users = self.users.write().await;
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
            let mut bots = self.bot_user_ids.write().await;
            if bot_flag {
                bots.insert(id);
            } else {
                bots.remove(&id);
            }
        }
        if let Some(self_flag) = is_self {
            let mut self_ids = self.user_is_self_ids.write().await;
            if self_flag {
                self_ids.insert(id);
            } else {
                self_ids.remove(&id);
            }
        }
    }

    pub(super) async fn register_auth_key(
        &self,
        bytes: [u8; 256],
        dc_id: Option<i32>,
        authorized: bool,
    ) -> i64 {
        let ak = AuthKey::from_bytes(bytes);
        let key_id = i64::from_le_bytes(ak.key_id());
        if let Some(dc) = dc_id {
            self.dynamic_dc_auth_keys
                .write()
                .await
                .insert((dc, key_id), ak);
        } else {
            self.global_auth_keys.write().await.insert(key_id, ak);
        }
        let mut authz = self.authorized_key_ids.write().await;
        if authorized {
            authz.insert(key_id);
        } else {
            authz.remove(&key_id);
        }
        key_id
    }

    pub(super) async fn seed_file_with_options(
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
                *b = file_id.wrapping_add(i as i64 * 17) as u8;
            }
            k
        });
        let enc_iv = opts.cdn_iv.unwrap_or_else(|| {
            let mut iv = [0u8; 16];
            for (i, b) in iv.iter_mut().enumerate() {
                *b = file_id.wrapping_add(i as i64 * 31 + 9) as u8;
            }
            iv
        });

        self.files.write().await.insert(file_id, bytes);
        let default_ref = self.fresh_file_ref.read().await.clone();
        let explicit_ref = opts.file_ref;
        let initial_ref = explicit_ref.clone().unwrap_or(default_ref);
        let refreshed_ref = opts.refreshed_ref.or_else(|| explicit_ref.clone());
        self.per_file_meta.write().await.insert(
            file_id,
            MockFileMeta {
                dc_id: opts.dc_id,
                cdn_enabled: opts.cdn_enabled,
                cdn_corrupt_hash: opts.cdn_corrupt_hash,
                file_ref: explicit_ref,
                refreshed_ref,
                ref_expired: opts.ref_expired,
                rejected_expired_once: false,
            },
        );
        let mut cdn_tokens = self.cdn_tokens.write().await;
        cdn_tokens.retain(|_, m| m.file_id != file_id);
        cdn_tokens.insert(
            token,
            CdnMockFile {
                file_id,
                encryption_key: enc_key,
                encryption_iv: enc_iv,
                corrupt_hash: opts.cdn_corrupt_hash,
            },
        );

        FileLocation::Document {
            dc_id,
            id: file_id,
            access_hash: file_access_hash(file_id),
            file_reference: initial_ref,
            thumb_size: None,
        }
    }

    pub(super) async fn reset_shared(&self, e2e_defaults: bool) {
        self.dynamic_dc_auth_keys.write().await.clear();
        self.global_auth_keys.write().await.clear();
        self.cdn_session_keys.write().await.clear();
        self.files.write().await.clear();
        self.per_file_meta.write().await.clear();
        self.peer_photos.write().await.clear();
        self.cdn_tokens.write().await.clear();
        *self.messages.write().await = MessageStore::default();
        self.users.write().await.clear();
        self.bot_user_ids.write().await.clear();
        self.user_is_self_ids.write().await.clear();
        self.chats.write().await.clear();
        self.channels.write().await.clear();
        self.unjoined_channels.write().await.clear();
        self.forbidden_channels.write().await.clear();
        self.channel_linked_chats.write().await.clear();
        self.forum_topics.write().await.clear();
        self.channel_participants.write().await.clear();
        self.chat_participants.write().await.clear();
        self.blocked_peers.write().await.clear();
        self.sent_records.lock().await.clear();
        self.uploaded_parts.lock().await.clear();
        self.uploaded_big_flags.lock().await.clear();
        self.uploaded_media_flags.lock().await.clear();
        self.next_uploaded_media_id
            .store(9_000_000_002, Ordering::Release);
        self.exported_auths.lock().await.clear();
        *self.fresh_file_ref.write().await = vec![0xaa, 0xbb, 0xcc, 0xdd];
        self.faults.clear_rules(true).await;

        {
            let mut authz = self.authorized_key_ids.write().await;
            authz.clear();
            if !e2e_defaults {
                for ak in self.dc_auth_keys.values() {
                    authz.insert(i64::from_le_bytes(ak.key_id()));
                }
            }
        }
        {
            let mut cfg = self.auth_cfg.write().await;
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

        self.qr_poll_counts.store(0, Ordering::Release);
        self.takeout_counter.store(9000, Ordering::Release);
        self.active_takeouts.write().await.clear();
        self.next_sent_msg_id.store(5000, Ordering::Release);
    }

    pub(super) async fn build_state_snapshot(
        &self,
        dc_ports: HashMap<String, u16>,
        active_takeouts: Vec<i64>,
    ) -> MockClusterStateSnapshot {
        let audit_log = self.audit_log.lock().await.clone();
        let sent_records = self.sent_records.lock().await.clone();
        let uploaded_parts = self.uploaded_parts.lock().await.clone();
        let uploaded_big_flags = self.uploaded_big_flags.lock().await.clone();
        let triggered_history = self.faults.snapshot().await.triggered_history;
        let mut authorized_key_ids: Vec<i64> = self
            .authorized_key_ids
            .read()
            .await
            .iter()
            .copied()
            .collect();
        authorized_key_ids.sort_unstable();

        let mut auth_keys = BTreeMap::new();
        for ak in self.dc_auth_keys.values() {
            auth_keys.insert(i64::from_le_bytes(ak.key_id()), ak.to_bytes().to_vec());
        }
        for ak in self.dynamic_dc_auth_keys.read().await.values() {
            auth_keys.insert(i64::from_le_bytes(ak.key_id()), ak.to_bytes().to_vec());
        }
        for (&kid, ak) in self.global_auth_keys.read().await.iter() {
            auth_keys.insert(kid, ak.to_bytes().to_vec());
        }

        let channels_map = self.channels.read().await;
        let unjoined = self.unjoined_channels.read().await;
        let linked = self.channel_linked_chats.read().await;
        let topics_map = self.forum_topics.read().await;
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
                    photo_id: ch.photo_id,
                },
            );
        }

        let cfg = self.auth_cfg.read().await.clone();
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

    pub(super) async fn get_uploaded_file(&self, file_id: i64) -> Option<(Vec<u8>, bool)> {
        let parts = self.uploaded_parts.lock().await;
        let map = parts.get(&file_id)?;
        let mut keys: Vec<i32> = map.keys().copied().collect();
        keys.sort_unstable();
        if keys.is_empty() || !keys.iter().enumerate().all(|(idx, key)| *key == idx as i32) {
            return None;
        }
        let mut assembled = Vec::new();
        for k in keys {
            if let Some(chunk) = map.get(&k) {
                assembled.extend_from_slice(chunk);
            }
        }
        let is_big = self
            .uploaded_big_flags
            .lock()
            .await
            .get(&file_id)
            .copied()
            .unwrap_or(false);
        Some((assembled, is_big))
    }
}
