//! Pure-domain core library for TDL Next.
//!
//! Contains zero UI (`clap`, `ratatui`, `crossterm`), HTTP (`axum`, `hyper`, `reqwest`),
//! SQLite, or MTProto-backend-specific (`grammers-*`) dependencies or exports.

pub mod chunk;
pub mod config;
pub mod domain;
pub mod error;
pub mod export;
pub mod expr;
pub mod links;
pub mod path;
pub mod tdata;
pub mod template;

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
pub use expr::{
    ChatDialog, ChatTopic, CompiledExpr, EnvMessage, EnvMessageMedia, ExprEnv, ExprEnvKind,
    ExprEvaluator, ExprInputMode, ExprValue, FieldEntry, FieldSchemaNode, FieldsIntrospector,
    ForwardEnv, ForwardFrom, RouteTarget, UploadEnv, decode_route_target, peer_set_lookup,
    resolve_expr_input,
};
pub use links::{
    LinkTarget, MessageSourceInput, ParsedLink, parse_link, parse_message_source, parse_peer_url,
};
pub use path::{
    SafePath, is_windows_reserved_name, sanitize_filename_component, validate_path_segment,
};
pub use tdata::{
    DBI_MTP_AUTHORIZATION, LOCAL_ENCRYPT_SALT_SIZE, STRONG_ITERATIONS_COUNT, TDF_MAGIC, TargetOs,
    TdataAccount, TdataAuthKey, TdataAuthorization, TdataDcOption, TdataKeyData, TdataMtpConfig,
    TdataReader, TdfFile, WIDE_IDS_TAG, account_data_prefix, compute_auth_key_id,
    create_legacy_local_key, create_local_key, decode_tdf_file, decrypt_local,
    discover_tdata_paths, discover_tdata_paths_for, encode_tdf_file, encrypt_local, open_tdf_file,
    parse_key_data, parse_mtp_authorization, parse_mtp_authorization_body, parse_mtp_config,
    parse_mtp_dc_option_bytes, tdesktop_file_key, tdesktop_md5, telegram_file_hash,
};
pub use template::{
    CompiledTemplate, FileTemplateContext, TemplateRenderer, TemplateValue, format_binary_bytes,
    format_go_date, tpl_camelcase, tpl_filenamify, tpl_kebabcase, tpl_replace, tpl_snakecase,
};
