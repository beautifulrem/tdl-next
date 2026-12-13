macro_rules! decode_tl {
    ($ty:ty, $cur:expr, $req_msg_id:expr) => {
        match <$ty as grammers_tl_types::Deserializable>::deserialize($cur) {
            Ok(req) => req,
            Err(_) => {
                return Some(crate::mock_dc::transport::RpcDispatchOutcome::Reply(
                    crate::crypto_server::encode_rpc_error($req_msg_id, 400, "BAD_REQUEST"),
                ));
            }
        }
    };
}

mod faults;
mod rpc_auth;
mod rpc_dialogs;
mod rpc_media;
mod rpc_send;
mod state;
mod transport;
mod types;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use grammers_crypto::AuthKey;
use grammers_tl_types::{self as tl, Identifiable};
use tokio::net::TcpListener;

use tdl_protocol::{BackendConfig, FileLocation, PeerIdKind, TdlSession};

pub use faults::{FaultRule, FaultScript, GenericFaultAction, GenericFaultRule};
pub(crate) use state::SeededMessage;
pub use state::{MockAuditEntry, MockRequestRecord, TcpMetricsSnapshot};
pub use transport::MockDcHandle;
pub use types::{
    MockAuthConfig, MockChannelSpec, MockChannelStateDto, MockChatSpec, MockClusterStateSnapshot,
    MockFileSeedOptions, MockForumTopicSpec, MockMessageExtras, MockMessageSpec, MockSelfUserDto,
    MockSentEntity, MockSentRecord, MockUserSpec,
};

use state::MockClusterShared;
use transport::spawn_dc;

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
        let shared = Arc::new(MockClusterShared::new(
            dc1_addr,
            dc1_media_addr,
            dc2_addr,
            dc2_media_addr,
            dc4_addr,
            dc4_media_addr,
            cdn203_addr,
            dc_auth_keys,
            initial_authorized,
            faults.clone(),
        ));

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

    fn all_handles(&self) -> [&MockDcHandle; 7] {
        [
            &self.dc1_primary,
            &self.dc1_media,
            &self.dc2_primary,
            &self.dc2_media,
            &self.dc4_primary,
            &self.dc4_media,
            &self.dc203_cdn,
        ]
    }

    /// Returns a map of DC role labels (`"1"`, `"1_media"`, `"2"`, `"2_media"`, `"4"`, `"4_media"`, `"203"`) to TCP ports.
    pub fn dc_ports(&self) -> HashMap<String, u16> {
        self.all_handles()
            .into_iter()
            .map(|h| {
                let key = if h.is_media_only {
                    format!("{}_media", h.dc_id)
                } else {
                    h.dc_id.to_string()
                };
                (key, h.addr.port())
            })
            .collect()
    }

    /// Returns the PEM-encoded test RSA public key for primary/media DCs.
    pub fn dc_public_key_pem(&self) -> &str {
        &self.shared.dc_rsa_key.pkcs1_pem
    }

    /// Returns the PEM-encoded test RSA public key for CDN DC 203.
    pub fn cdn_public_key_pem(&self) -> &str {
        &self.shared.cdn_rsa_key.pkcs1_pem
    }

    /// Evicts dynamically negotiated auth keys for `dc_id` so subsequent RPCs return `-404`.
    pub async fn evict_dynamic_dc_auth_keys(&self, dc_id: i32) {
        self.shared
            .dynamic_dc_auth_keys
            .write()
            .await
            .retain(|&(d, _), _| d != dc_id);
    }

    /// Returns `base` pointed at this cluster: DC 1 resolves to the mock primary and the test
    /// RSA keys for its DCs and CDN DC 203 are trusted. Every other field comes from `base`.
    pub fn backend_config(&self, base: BackendConfig) -> BackendConfig {
        BackendConfig {
            endpoint_override: Some((1, self.dc1_primary.addr)),
            test_dc_pubkey_pem: Some(self.dc_public_key_pem().to_string()),
            test_cdn_pubkey_pem: Some(self.cdn_public_key_pem().to_string()),
            ..base
        }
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
        self.shared
            .seed_user_with_flags(spec, is_bot, is_self)
            .await;
    }

    /// Upserts a participant user from partial fields without clobbering existing metadata when omitted.
    #[expect(
        clippy::too_many_arguments,
        reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
    )]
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
        self.shared
            .upsert_participant_user(
                id,
                access_hash,
                username,
                first_name,
                last_name,
                phone,
                photo_id,
                is_bot,
                is_self,
            )
            .await;
    }

    /// Seeds a mock legacy chat (used for `messages.getChats` / `OriginRef::ChatPhoto`).
    pub async fn seed_chat(&self, spec: MockChatSpec) {
        self.shared.chats.write().await.insert(spec.id, spec);
    }

    /// Seeds a mock channel/supergroup (used for `channels.getChannels` / `OriginRef::ChatPhoto`).
    pub async fn seed_channel(&self, spec: MockChannelSpec) {
        let id = spec.id;
        self.shared.channels.write().await.insert(id, spec);
        self.shared.forbidden_channels.write().await.remove(&id);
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
        self.shared.forbidden_channels.write().await.remove(&id);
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
        self.shared.channels.write().await.remove(&channel_id);
        self.shared
            .unjoined_channels
            .write()
            .await
            .remove(&channel_id);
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

    pub(crate) async fn clear_channel_linked_chat(&self, channel_id: i64) {
        self.shared
            .channel_linked_chats
            .write()
            .await
            .remove(&channel_id);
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
        self.update_channel_participants(channel_id, false, [(bucket.to_owned(), user_ids)])
            .await;
    }

    pub(crate) async fn update_channel_participants(
        &self,
        channel_id: i64,
        replace: bool,
        buckets: impl IntoIterator<Item = (String, Vec<i64>)>,
    ) {
        let mut participants = self.shared.channel_participants.write().await;
        if replace {
            participants.retain(|(id, _), _| *id != channel_id);
        }
        for (bucket, ids) in buckets {
            participants.insert((channel_id, bucket), ids);
        }
    }

    /// Seeds participants for a legacy group chat (`messages.getFullChat`).
    pub async fn seed_chat_participants(&self, chat_id: i64, user_ids: Vec<i64>) {
        self.shared
            .chat_participants
            .write()
            .await
            .insert(chat_id, Some(user_ids));
    }

    /// Returns `chatParticipantsForbidden` until a visible membership is seeded.
    pub async fn hide_chat_participants(&self, chat_id: i64) {
        self.shared
            .chat_participants
            .write()
            .await
            .insert(chat_id, None);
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

    /// Registers an arbitrary 256-byte MTProto auth key (for `tdln recover` / external session pre-seeding).
    pub async fn register_auth_key(
        &self,
        bytes: [u8; 256],
        dc_id: Option<i32>,
        authorized: bool,
    ) -> i64 {
        self.shared
            .register_auth_key(bytes, dc_id, authorized)
            .await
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

    /// Clears both the global audit log (resetting `audit_seq` under the lock) and all per-DC
    /// `request_log` entries.
    pub async fn clear_audit_log(&self) {
        {
            let mut log = self.shared.audit_log.lock().await;
            log.clear();
            self.shared.audit_seq.store(1, Ordering::Release);
        }
        for h in self.all_handles() {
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
            .keys()
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Creates a [`TdlSession`] pre-seeded with mock primary/media endpoints & DC1/DC2/DC4 keys
    /// (CDN DC203 has NO pre-seeded key so real RSA+DH runs over the wire).
    pub fn build_client_session(&self) -> Arc<TdlSession> {
        let session = TdlSession::new(1);
        for (h, key) in [
            (&self.dc1_primary, Some(self.dc1_key_bytes)),
            (&self.dc1_media, None),
            (&self.dc2_primary, Some(self.dc2_key_bytes)),
            (&self.dc2_media, None),
            (&self.dc4_primary, Some(self.dc4_key_bytes)),
            (&self.dc4_media, None),
            (&self.dc203_cdn, None),
        ] {
            session.set_dc_endpoint(h.dc_id, h.addr, key, h.is_media_only, h.is_cdn);
        }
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
        self.shared
            .seed_file_with_options(file_id, bytes, opts)
            .await
    }

    /// Seeds a mock message (used for `FILE_REFERENCE_EXPIRED` refresh and media groups).
    pub async fn seed_message(&self, spec: MockMessageSpec) {
        self.seed_message_rich(spec, MockMessageExtras::default())
            .await;
    }

    /// Seeds a mock message with rich metadata (date, reply/thread IDs, noforwards, service/text-only, photo/MIME).
    pub async fn seed_message_rich(&self, spec: MockMessageSpec, extras: MockMessageExtras) {
        self.seed_dialog_message(SeededMessage {
            kind: None,
            spec,
            extras,
        })
        .await;
    }

    pub(crate) async fn seed_dialog_message(&self, message: SeededMessage) {
        let self_uid = self.shared.auth_cfg.read().await.user_id;
        let inferred =
            rpc_dialogs::message_peer_kind(&self.shared, message.spec.peer_id, self_uid).await;
        self.shared.messages.write().await.insert(message, inferred);
    }

    pub(crate) async fn replace_chat_messages(
        &self,
        peer_id: i64,
        kind: Option<PeerIdKind>,
        batch: Vec<SeededMessage>,
    ) {
        let self_uid = self.shared.auth_cfg.read().await.user_id;
        let inferred = rpc_dialogs::message_peer_kind(&self.shared, peer_id, self_uid).await;
        self.shared.messages.write().await.replace(
            peer_id,
            kind.unwrap_or(inferred),
            inferred,
            batch,
        );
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
    pub async fn reset(&self, e2e_defaults: bool, seed_default: bool) {
        // Cancel all active connections and sleeping/stalled RPC tasks before clearing state
        // so pre-reset handlers cannot wake up later and contaminate subsequent tests.
        for h in self.all_handles() {
            h.reset_connections().await;
        }
        self.shared.reset_shared(e2e_defaults).await;
        self.clear_audit_log().await;
        for h in self.all_handles() {
            h.metrics.total_connections.store(0, Ordering::Release);
            h.metrics.max_concurrent_connections.store(
                h.metrics.active_connections.load(Ordering::Acquire),
                Ordering::Release,
            );
            h.metrics.max_concurrent_uploads.store(
                h.metrics.in_flight_uploads.load(Ordering::Acquire),
                Ordering::Release,
            );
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
        let active_takeouts = self.active_takeouts().await;
        self.shared
            .build_state_snapshot(dc_ports, active_takeouts)
            .await
    }

    /// Returns assembled uploaded bytes + whether `saveBigFilePart` was used.
    pub async fn get_uploaded_file(&self, file_id: i64) -> Option<(Vec<u8>, bool)> {
        self.shared.get_uploaded_file(file_id).await
    }

    pub fn deterministic_bytes(size: usize, seed: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(size);
        for i in 0..size {
            out.push(((i.wrapping_mul(37) ^ (i >> 8) ^ (seed as usize)) & 0xff) as u8);
        }
        out
    }
}
