use std::collections::{BTreeMap, HashMap};

use super::state::MockAuditEntry;

#[derive(Debug, Clone)]
pub(super) struct CdnMockFile {
    pub(super) file_id: i64,
    pub(super) encryption_key: [u8; 32],
    pub(super) encryption_iv: [u8; 16],
    pub(super) corrupt_hash: bool,
}

#[derive(Debug, Clone)]
pub(super) struct MockFileMeta {
    pub(super) dc_id: Option<i32>,
    pub(super) cdn_enabled: bool,
    pub(super) cdn_corrupt_hash: bool,
    pub(super) file_ref: Option<Vec<u8>>,
    pub(super) refreshed_ref: Option<Vec<u8>>,
    pub(super) ref_expired: bool,
    pub(super) rejected_expired_once: bool,
}

/// Options for [`super::MockTelegramCluster::seed_file_with_options`].
#[derive(Debug, Clone, Default)]
pub struct MockFileSeedOptions {
    pub dc_id: Option<i32>,
    pub cdn_enabled: bool,
    pub cdn_corrupt_hash: bool,
    pub cdn_key: Option<[u8; 32]>,
    pub cdn_iv: Option<[u8; 16]>,
    pub file_token: Option<Vec<u8>>,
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

impl MockChannelSpec {
    pub fn broadcast(id: i64, access_hash: i64, title: &str, username: Option<&str>) -> Self {
        Self {
            id,
            access_hash,
            title: title.into(),
            username: username.map(str::to_owned),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        }
    }

    pub fn megagroup(id: i64, access_hash: i64, title: &str, username: Option<&str>) -> Self {
        Self {
            broadcast: false,
            megagroup: true,
            ..Self::broadcast(id, access_hash, title, username)
        }
    }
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
    pub supports_streaming: bool,
    pub has_audio_meta: bool,
    pub audio_duration_secs: Option<i32>,
    pub existing_media: bool,
    pub forwarded_msg_ids: Vec<i32>,
    pub album_captions: Vec<String>,
    pub album_media_kinds: Vec<String>,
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
    /// Makes the file a 16:9 video of this height.
    pub video_height: Option<i32>,
    /// File ID and height of each converted version of the video.
    pub alt_videos: Vec<(i64, i32)>,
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
            video_height: None,
            alt_videos: Vec::new(),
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
}

impl MockMessageSpec {
    pub fn new(peer_id: i64, id: i32, text: impl Into<String>) -> Self {
        Self {
            peer_id,
            id,
            text: text.into(),
            grouped_id: None,
            file_id: 0,
            file_name: String::new(),
            dc_id: 1,
        }
    }

    pub fn with_file(mut self, id: i64, name: impl Into<String>) -> Self {
        self.file_id = id;
        self.file_name = name.into();
        self
    }
}

/// Synthetic auth / 2FA / QR / logout configuration for [`super::MockTelegramCluster`].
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub photo_id: Option<(i64, i32)>,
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

/// Complete point-in-time snapshot of [`super::MockTelegramCluster`] state for `/v1/state`.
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
