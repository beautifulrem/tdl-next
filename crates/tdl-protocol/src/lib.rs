//! Clean-room AGPL-3.0 MTProto protocol layer for TDL Next, built on `grammers` 0.12.
//!
//! No `grammers-*` type appears in the public API. Other crates program against
//! [`MtprotoBackend`] and [`MediaPool`] (implemented by [`GrammersBackend`]), [`TdlSession`]
//! and its [`SessionSnapshot`], [`ProxyConfig`], the pure-domain value types, and
//! [`net_status`] for connection progress.

mod auth;
mod cdn;
mod chunk;
mod dc_locks;
mod error;
mod fileref;
mod grammers_backend;
mod lanes;
mod links;
pub mod net_status;
mod ntp;
mod proxy;
mod session;
mod takeout;
mod traits;
mod types;

#[doc(hidden)]
pub use async_trait::async_trait;
pub use auth::{AuthOutcome, CodeToken, PasswordChallenge, QrLoginStep};
pub use cdn::compute_rsa_fingerprint;
pub use chunk::{
    BIG_FILE_THRESHOLD, ChunkSpec, MAX_DOWNLOAD_CHUNK_SIZE, MAX_PLANNED_CHUNKS,
    MAX_UPLOAD_PART_SIZE, ONE_MIB, should_use_big_file, validate_download_chunk,
    validate_upload_part,
};
pub use error::ProtocolError;
pub use grammers_backend::{BackendConfig, GrammersBackend};
pub use links::{LinkTarget, ParsedLink, parse_link, parse_peer_url};
pub use proxy::{LoopbackSocksBridge, ProxyConfig};
pub use session::{
    SessionSnapshot, SnapshotChannelState, SnapshotDcOption, SnapshotPeer, SnapshotUpdatesState,
    TdlSession,
};
pub use traits::{MediaPool, MtprotoBackend};
pub use types::{
    AppConfigHints, AudioMeta, CdnRedirectInfo, DcEndpointTable, DcOptionInfo, DialogSummary,
    DownloadChunk, ExportedAuth, FileHashEntry, FileLocation, ForumTopicSummary, ForwardRequest,
    HistoryQuery, LaneLease, MediaLanePurpose, MediaPoolMetrics, MediaSummary, MessageEntityData,
    MessageEntityKind, MessageSummary, OriginRef, ParticipantFilter, PeerIdKind, PeerRefData,
    SendExistingMediaItem, SendExistingMediaRequest, SendMediaRequest, SendTextRequest,
    TakeoutConfig, TakeoutSessionId, UploadedFileDescriptor, UserSummary, VideoMeta,
};

/// Encodes `bytes` as lowercase hexadecimal ASCII without separators.
pub fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Constant-time byte-slice equality comparison (returns `false` when lengths differ).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
