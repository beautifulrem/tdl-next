//! Pure-domain core library for TDL Next.
//!
//! Contains zero UI (`clap`, `ratatui`, `crossterm`), HTTP (`axum`, `hyper`, `reqwest`),
//! or SQLite dependencies. Wire-level value types are re-exported from `tdl-protocol`
//! (so this crate links the protocol stack), while `grammers-*` backend types stay
//! private to `tdl-protocol`.

pub mod brand;
pub mod chunk;
pub mod config;
pub mod domain;
pub mod error;
pub mod export;
pub mod links;
pub mod path;
pub mod tdata;
pub mod template;
pub mod text;

// Curated pure-domain value types from `tdl-protocol` (no `grammers-*` or backend traits).
pub use tdl_protocol::{
    AppConfigHints, AudioMeta, BIG_FILE_THRESHOLD, DcEndpointTable, DcOptionInfo, DialogSummary,
    FileLocation, ForumTopicSummary, HistoryQuery, MAX_DOWNLOAD_CHUNK_SIZE, MAX_UPLOAD_PART_SIZE,
    MediaSummary, MessageEntityData, MessageEntityKind, MessageSummary, ONE_MIB, OriginRef,
    ParticipantFilter, PeerIdKind, PeerRefData, ProxyConfig, TakeoutConfig, TakeoutSessionId,
    UserSummary, VideoMeta, plan_download_chunks, should_use_big_file, validate_download_chunk,
    validate_upload_part,
};

pub use chunk::{ByteRange, ChunkAlign, ChunkBitmap, ChunkSpec};
pub use config::{
    AppConfig, AppProfile, BUILTIN_APP_HASH, BUILTIN_APP_ID, DEFAULT_DL_TEMPLATE, DESKTOP_APP_HASH,
    DESKTOP_APP_ID, Namespace, StorageConfig, StorageKind, parse_go_duration,
};
pub use domain::{MediaDescriptor, TransferId, TransferKind, TransferState, TransferTask};
pub use error::CoreError;
pub use export::{
    ExportParseOptions, ExportStreamParser, ExportStreamSummary, ExportedMessageMeta,
};
pub use links::{
    LinkTarget, MessageSourceInput, ParsedLink, parse_link, parse_message_source, parse_peer_url,
};
pub use path::{
    SafePath, is_windows_reserved_name, sanitize_filename_component, validate_path_segment,
};
pub use tdata::{
    DBI_MTP_AUTHORIZATION, LOCAL_ENCRYPT_SALT_SIZE, MAX_TDF_FILE_BYTES, STRONG_ITERATIONS_COUNT,
    TDF_MAGIC, TargetOs, TdataAccount, TdataAuthKey, TdataAuthorization, TdataDcOption,
    TdataKeyData, TdataMtpConfig, TdataReader, TdfFile, WIDE_IDS_TAG, account_data_prefix,
    compute_auth_key_id, create_legacy_local_key, create_local_key, decrypt_local,
    discover_tdata_paths, discover_tdata_paths_for, encode_tdf_file, encrypt_local, open_tdf_file,
    parse_key_data, parse_mtp_authorization, parse_mtp_authorization_body, parse_mtp_config,
    parse_mtp_dc_option_bytes, tdesktop_file_key, tdesktop_md5, telegram_file_hash,
};
pub use template::{
    CompiledTemplate, FileTemplateContext, TemplateRenderer, format_binary_bytes, tpl_filenamify,
};
pub use text::{
    display_width, format_duration_secs, format_rate, is_bidi_control, pad_to_width,
    sanitize_single_line, truncate_to_width,
};
