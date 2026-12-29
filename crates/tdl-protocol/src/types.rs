use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

/// Kind of Telegram peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PeerIdKind {
    User,
    Chat,
    Channel,
}

impl PeerIdKind {
    /// Stable peer type for command output, paired with the raw numeric ID.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Chat => "chat",
            Self::Channel => "channel",
        }
    }
}

/// Pure-domain peer identity + access hash.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PeerRefData {
    pub id: i64,
    pub kind: PeerIdKind,
    pub access_hash: Option<i64>,
}

/// Extracted `DcOption` entry from `help.getConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DcOptionInfo {
    pub id: i32,
    pub addr: SocketAddr,
    pub media_only: bool,
    pub tcpo_only: bool,
    pub cdn: bool,
    pub is_static: bool,
}

impl DcOptionInfo {
    /// Records the address in the map for its family: a static address replaces the
    /// current entry, any other only fills a gap.
    pub(crate) fn record_addr(
        &self,
        v4: &mut HashMap<i32, SocketAddr>,
        v6: &mut HashMap<i32, SocketAddr>,
    ) {
        let map = if self.addr.is_ipv6() { v6 } else { v4 };
        if self.is_static {
            map.insert(self.id, self.addr);
        } else {
            map.entry(self.id).or_insert(self.addr);
        }
    }
}

/// Routing table built from Telegram `DcOption` entries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DcEndpointTable {
    pub primary_v4: HashMap<i32, SocketAddr>,
    pub primary_v6: HashMap<i32, SocketAddr>,
    pub media_only_v4: HashMap<i32, SocketAddr>,
    pub media_only_v6: HashMap<i32, SocketAddr>,
    pub cdn_v4: HashMap<i32, SocketAddr>,
    pub cdn_v6: HashMap<i32, SocketAddr>,
}

impl DcEndpointTable {
    /// Returns the preferred media endpoint for `dc_id` (`media_only` preferred over primary).
    pub fn preferred_media_addr(&self, dc_id: i32, use_ipv6: bool) -> Option<(SocketAddr, bool)> {
        if use_ipv6 {
            if let Some(&addr) = self.media_only_v6.get(&dc_id) {
                return Some((addr, true));
            }
            if let Some(&addr) = self.primary_v6.get(&dc_id) {
                return Some((addr, false));
            }
        }
        if let Some(&addr) = self.media_only_v4.get(&dc_id) {
            return Some((addr, true));
        }
        self.primary_v4.get(&dc_id).map(|&addr| (addr, false))
    }

    /// Returns the primary RPC endpoint for `dc_id`.
    pub fn primary_addr(&self, dc_id: i32, use_ipv6: bool) -> Option<SocketAddr> {
        if use_ipv6 && let Some(&addr) = self.primary_v6.get(&dc_id) {
            return Some(addr);
        }
        self.primary_v4.get(&dc_id).copied()
    }

    /// Returns the CDN endpoint for `dc_id`.
    pub fn cdn_addr(&self, dc_id: i32, use_ipv6: bool) -> Option<SocketAddr> {
        if use_ipv6 && let Some(&addr) = self.cdn_v6.get(&dc_id) {
            return Some(addr);
        }
        self.cdn_v4.get(&dc_id).copied()
    }
}

/// File location descriptor decoupled from TL types.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileLocation {
    Document {
        dc_id: i32,
        id: i64,
        access_hash: i64,
        file_reference: Vec<u8>,
        thumb_size: Option<String>,
    },
    Photo {
        dc_id: i32,
        id: i64,
        access_hash: i64,
        file_reference: Vec<u8>,
        thumb_size: String,
    },
    PeerPhoto {
        dc_id: i32,
        peer: PeerRefData,
        photo_id: i64,
        big: bool,
    },
}

/// Stable identity of one media rendition, shared by resume checks and HTTP validators.
/// A DC migration, refreshed file reference or new access hash leaves this unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum PayloadId<'a> {
    /// Document ID and thumbnail size (empty for the original).
    Document(i64, &'a str),
    /// Photo ID and requested size.
    Photo(i64, &'a str),
    PeerPhoto {
        kind: PeerIdKind,
        peer_id: i64,
        photo_id: i64,
        big: bool,
    },
}

impl FileLocation {
    /// Identifies the requested bytes independently of the route used to fetch them.
    pub fn payload_id(&self) -> PayloadId<'_> {
        match self {
            Self::Document { id, thumb_size, .. } => {
                PayloadId::Document(*id, thumb_size.as_deref().unwrap_or_default())
            }
            Self::Photo { id, thumb_size, .. } => PayloadId::Photo(*id, thumb_size),
            Self::PeerPhoto {
                peer,
                photo_id,
                big,
                ..
            } => PayloadId::PeerPhoto {
                kind: peer.kind,
                peer_id: peer.id,
                photo_id: *photo_id,
                big: *big,
            },
        }
    }

    /// Returns the datacenter ID hosting this file.
    pub fn dc_id(&self) -> i32 {
        match self {
            Self::Document { dc_id, .. }
            | Self::Photo { dc_id, .. }
            | Self::PeerPhoto { dc_id, .. } => *dc_id,
        }
    }

    /// Returns a clone of this location with an updated `file_reference`.
    pub fn with_file_reference(&self, file_reference: Vec<u8>) -> Self {
        let mut cloned = self.clone();
        match &mut cloned {
            Self::Document {
                file_reference: r, ..
            }
            | Self::Photo {
                file_reference: r, ..
            } => *r = file_reference,
            Self::PeerPhoto { .. } => {}
        }
        cloned
    }

    /// Returns a clone of this location targeting `new_dc_id`.
    pub fn with_dc_id(&self, new_dc_id: i32) -> Self {
        let mut cloned = self.clone();
        match &mut cloned {
            Self::Document { dc_id, .. }
            | Self::Photo { dc_id, .. }
            | Self::PeerPhoto { dc_id, .. } => *dc_id = new_dc_id,
        }
        cloned
    }
}

/// Origin context used to refresh expired `file_reference` tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OriginRef {
    Message { peer: PeerRefData, message_id: i32 },
    UserProfile { user: PeerRefData },
    ChatPhoto { chat: PeerRefData },
    Unknown,
}

/// Decrypted chunk returned from `upload.getFile` or verified CDN download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadChunk {
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub mtime: i32,
}

/// Expected SHA-256 hash range for encrypted CDN content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHashEntry {
    pub offset: u64,
    pub limit: i32,
    pub hash: [u8; 32],
}

/// Redirect metadata returned by `upload.fileCdnRedirect`.
#[derive(Clone, PartialEq, Eq)]
pub struct CdnRedirectInfo {
    pub dc_id: i32,
    pub file_token: Vec<u8>,
    pub encryption_key: [u8; 32],
    pub encryption_iv: [u8; 16],
    pub file_hashes: Vec<FileHashEntry>,
    pub location: Option<FileLocation>,
    /// The original getFile session, reused only for fallback reads on the master DC.
    pub takeout_id: Option<TakeoutSessionId>,
}

impl fmt::Debug for CdnRedirectInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdnRedirectInfo")
            .field("dc_id", &self.dc_id)
            .field("file_token_len", &self.file_token.len())
            .field("encryption_key", &"[REDACTED]")
            .field("encryption_iv", &"[REDACTED]")
            .field("file_hashes_count", &self.file_hashes.len())
            .field("location", &self.location)
            .finish()
    }
}

impl Drop for CdnRedirectInfo {
    fn drop(&mut self) {
        self.file_token.zeroize();
        self.encryption_key.zeroize();
        self.encryption_iv.zeroize();
    }
}

/// RAII lease on an isolated media lane socket.
#[derive(Debug)]
pub struct LaneLease {
    pub dc_id: i32,
    pub lane_index: usize,
    pub is_media_only: bool,
    pub session_id_tag: u64,
    pub(crate) in_flight: Arc<AtomicUsize>,
}

impl LaneLease {
    /// Constructs a new [`LaneLease`] incrementing/tracking `in_flight` until drop.
    pub fn new(
        dc_id: i32,
        lane_index: usize,
        is_media_only: bool,
        session_id_tag: u64,
        in_flight: Arc<AtomicUsize>,
    ) -> Self {
        in_flight.fetch_add(1, Ordering::AcqRel);
        Self {
            dc_id,
            lane_index,
            is_media_only,
            session_id_tag,
            in_flight,
        }
    }

    /// Returns the number of requests currently in flight on this lane.
    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }
}

impl Drop for LaneLease {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Point-in-time snapshot of active media lanes across DCs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaPoolMetrics {
    pub total_lanes: usize,
    pub total_in_flight: usize,
    pub lanes_per_dc: HashMap<i32, usize>,
    pub media_only_dcs: Vec<i32>,
}

/// Exported cross-DC authorization payload.
#[derive(Clone, PartialEq, Eq)]
pub struct ExportedAuth {
    pub id: i64,
    pub bytes: Vec<u8>,
}

impl fmt::Debug for ExportedAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExportedAuth")
            .field("id", &self.id)
            .field("bytes", &"[REDACTED]")
            .finish()
    }
}

impl Drop for ExportedAuth {
    fn drop(&mut self) {
        self.bytes.zeroize();
    }
}

/// Configuration for `account.initTakeoutSession`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeoutConfig {
    pub contacts: bool,
    pub message_users: bool,
    pub message_chats: bool,
    pub message_megagroups: bool,
    pub message_channels: bool,
    pub files: bool,
    pub file_max_size: Option<i64>,
}

impl Default for TakeoutConfig {
    fn default() -> Self {
        Self {
            contacts: true,
            message_users: true,
            message_chats: true,
            message_megagroups: true,
            message_channels: true,
            files: true,
            file_max_size: Some(4000 * 1024 * 1024),
        }
    }
}

/// Takeout session identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TakeoutSessionId(pub i64);

/// Video metadata attached to a document or uploaded video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VideoMeta {
    pub duration_ms: u64,
    pub width: i32,
    pub height: i32,
    pub supports_streaming: bool,
    pub round_message: bool,
}

/// Audio/voice metadata attached to a document or uploaded audio.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AudioMeta {
    pub duration_secs: i32,
    pub title: Option<String>,
    pub performer: Option<String>,
    pub voice: bool,
}

/// Message formatting entity kind decoupled from TL types.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MessageEntityKind {
    Bold,
    Italic,
    Code,
    Pre { language: String },
    TextUrl { url: String },
    MentionName { user_id: i64 },
    Underline,
    Strike,
    Blockquote { collapsed: bool },
    Spoiler,
}

/// Message formatting entity span (`offset` and `length` in UTF-16 code units).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MessageEntityData {
    pub offset: i32,
    pub length: i32,
    pub kind: MessageEntityKind,
}

/// Forum topic summary returned by `list_forum_topics`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForumTopicSummary {
    pub id: i32,
    pub title: String,
}

/// Parameters for `get_history` and `get_replies` pagination.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryQuery {
    pub offset_id: i32,
    pub offset_date: i32,
    /// Shift the page by this many history entries relative to the cursor.
    /// Negative values select newer entries, even when message IDs have gaps.
    #[serde(default)]
    pub add_offset: i32,
    pub limit: i32,
    pub min_id: i32,
    pub takeout_id: Option<TakeoutSessionId>,
}

/// One page returned by `get_history_page` or `get_replies_page`, including
/// the raw Telegram tail cursor across regular, service, and empty entries.
/// A cursor with no extracted messages is a filtered page. An empty page
/// without a cursor means there are no more raw entries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub messages: Vec<MessageSummary>,
    pub next_offset_id: Option<i32>,
}

/// Filter for `list_participants`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParticipantFilter {
    #[default]
    Default,
    Admins,
    Kicked {
        query: String,
    },
    Banned {
        query: String,
    },
    Bots,
    Search {
        query: String,
    },
}

/// Request to send a text message (`messages.sendMessage`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendTextRequest {
    pub target: PeerRefData,
    pub text: String,
    pub entities: Vec<MessageEntityData>,
    pub reply_to_topic_id: Option<i32>,
    pub silent: bool,
}

/// Media descriptor extracted from a Telegram message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSummary {
    pub file_name: Option<String>,
    pub mime_type: Option<String>,
    pub size: Option<u64>,
    pub location: FileLocation,
    pub origin: OriginRef,
    pub video_meta: Option<VideoMeta>,
    pub audio_meta: Option<AudioMeta>,
}

/// Message summary returned by protocol queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSummary {
    pub id: i32,
    pub peer: PeerRefData,
    pub from_id: Option<i64>,
    pub reply_to_msg_id: Option<i32>,
    pub reply_to_top_id: Option<i32>,
    pub grouped_id: Option<i64>,
    pub date: i32,
    pub text: String,
    pub media: Option<MediaSummary>,
    /// Other qualities of the video in `media`.
    pub alt_videos: Vec<MediaSummary>,
    pub views: Option<i32>,
    pub forwards: Option<i32>,
    pub mentioned: bool,
    pub silent: bool,
    pub from_scheduled: bool,
    pub pinned: bool,
    /// The message or its enclosing group or channel restricts forwarding.
    pub noforwards: bool,
    pub entities: Vec<MessageEntityData>,
}

/// Dialog summary returned by `list_dialogs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialogSummary {
    pub peer: PeerRefData,
    pub title: String,
    pub username: Option<String>,
    pub is_forum: bool,
    pub is_broadcast: bool,
    pub is_megagroup: bool,
    pub noforwards: bool,
}

/// Participant summary returned by `list_participants`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSummary {
    pub id: i64,
    pub access_hash: Option<i64>,
    pub username: Option<String>,
    pub phone: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub is_bot: bool,
}

/// Uploaded input file descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedFileDescriptor {
    pub file_id: i64,
    pub parts: i32,
    pub name: String,
    pub md5_checksum: String,
    pub is_big: bool,
    pub mime_type: String,
    pub is_photo: bool,
    pub caption: String,
    pub caption_entities: Vec<MessageEntityData>,
    pub thumb: Option<Box<UploadedFileDescriptor>>,
    pub video_meta: Option<VideoMeta>,
    pub audio_meta: Option<AudioMeta>,
    pub force_file: bool,
}

/// Request to send one or more uploaded media files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendMediaRequest {
    pub target: PeerRefData,
    pub reply_to_topic_id: Option<i32>,
    pub silent: bool,
    pub items: Vec<UploadedFileDescriptor>,
}

/// Existing Telegram-hosted media item for server-side copy (`forward --mode clone` when unprotected).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendExistingMediaItem {
    pub location: FileLocation,
    pub caption: String,
    pub caption_entities: Vec<MessageEntityData>,
}

/// Request to send one or more already-hosted Telegram media items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendExistingMediaRequest {
    pub target: PeerRefData,
    pub reply_to_topic_id: Option<i32>,
    pub silent: bool,
    pub items: Vec<SendExistingMediaItem>,
}

/// Request to forward messages between peers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardRequest {
    pub from: PeerRefData,
    pub to: PeerRefData,
    pub message_ids: Vec<i32>,
    pub drop_author: bool,
    pub drop_captions: bool,
    pub silent: bool,
    pub reply_to_topic_id: Option<i32>,
}

/// `appConfig` settings from Telegram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfigHints {
    pub small_queue_max_active_operations_count: usize,
    pub large_queue_max_active_operations_count: usize,
    /// Telegram asks clients not to use `MessageSummary::alt_videos`.
    pub video_ignore_alt_documents: bool,
}

impl Default for AppConfigHints {
    fn default() -> Self {
        Self {
            small_queue_max_active_operations_count: 5,
            large_queue_max_active_operations_count: 2,
            video_ignore_alt_documents: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(id: i32, addr: &str, media_only: bool, cdn: bool, is_static: bool) -> DcOptionInfo {
        DcOptionInfo {
            id,
            addr: addr.parse().expect("addr"),
            media_only,
            tcpo_only: false,
            cdn,
            is_static,
        }
    }

    #[test]
    fn record_addr_routes_by_family_and_lets_static_addresses_win() {
        let mut v4 = HashMap::new();
        let mut v6 = HashMap::new();
        for entry in [
            opt(2, "10.0.0.1:443", false, false, false),
            opt(2, "10.0.0.2:443", false, false, false),
            opt(4, "10.0.0.3:443", false, false, false),
            opt(4, "10.0.0.4:443", false, false, true),
            opt(2, "[2001:db8::1]:443", false, false, false),
            opt(2, "[2001:db8::2]:443", false, false, true),
        ] {
            entry.record_addr(&mut v4, &mut v6);
        }
        let addr = |s: &str| s.parse::<SocketAddr>().expect("addr");

        // A non-static address only fills a gap; a static one replaces what is there.
        assert_eq!(v4[&2], addr("10.0.0.1:443"));
        assert_eq!(v4[&4], addr("10.0.0.4:443"));
        assert_eq!(v6[&2], addr("[2001:db8::2]:443"));
    }

    #[test]
    fn debug_redacts_protocol_secrets() {
        let redirect = CdnRedirectInfo {
            dc_id: 203,
            file_token: b"super-secret-token".to_vec(),
            encryption_key: [0xAB; 32],
            encryption_iv: [0xCD; 16],
            file_hashes: Vec::new(),
            location: None,
            takeout_id: Some(TakeoutSessionId(123456)),
        };
        let dbg = format!("{redirect:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("171")); // 0xAB
        assert!(!dbg.contains("205")); // 0xCD
        assert!(!dbg.contains("123456"));

        let exported = ExportedAuth {
            id: 7,
            bytes: vec![0xDE, 0xAD, 0xBE, 0xEF],
        };
        let exp_dbg = format!("{exported:?}");
        assert!(exp_dbg.contains("[REDACTED]"));
        assert!(!exp_dbg.contains("222"));

        let snap_dc = crate::SnapshotDcOption {
            id: 2,
            ipv4: "127.0.0.1:443".parse().expect("v4"),
            ipv6: "[::1]:443".parse().expect("v6"),
            auth_key_hex: Some("aabbccdd".repeat(64)),
        };
        let snap_dbg = format!("{snap_dc:?}");
        assert!(snap_dbg.contains("[REDACTED]"));
        assert!(!snap_dbg.contains("aabbccdd"));
    }
}
