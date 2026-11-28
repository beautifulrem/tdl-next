//! Clean-room AGPL-3.0 MTProto protocol abstraction for TDL Next.
//!
//! All `grammers-*` types are strictly crate-private (`pub(crate)`); downstream crates
//! (`tdl-engine`, `tdl-testkit`) interact exclusively via [`MtprotoBackend`], [`MediaPool`],
//! [`TdlSession`], [`ProxyConfig`], and pure-domain types.

pub mod auth;
pub mod cdn;
pub mod chunk;
pub mod error;
pub mod fileref;
pub mod grammers_backend;
pub mod lanes;
pub mod links;
pub mod ntp;
pub mod proxy;
pub mod session;
pub mod takeout;
pub mod traits;
pub mod types;

pub use auth::{AuthOutcome, CodeToken, PasswordChallenge, QrLoginStep, format_qr_login_url};
pub use cdn::{compute_rsa_fingerprint, decrypt_cdn_chunk, verify_cdn_hashes};
pub use chunk::{
    BIG_FILE_THRESHOLD, ChunkSpec, MAX_DOWNLOAD_CHUNK_SIZE, MAX_UPLOAD_PART_SIZE, ONE_MIB,
    plan_download_chunks, should_use_big_file, validate_download_chunk, validate_upload_part,
};
pub use error::ProtocolError;
pub use grammers_backend::{BackendConfig, GrammersBackend};
pub use lanes::MediaLaneConfig;
pub use links::{LinkTarget, ParsedLink, parse_link, parse_peer_url};
pub use ntp::query_ntp_offset_ms;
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
