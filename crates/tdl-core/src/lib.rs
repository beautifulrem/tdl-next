//! Pure-domain core library for TDL Next.
//!
//! Contains zero UI (`clap`, `ratatui`, `crossterm`), HTTP (`axum`, `hyper`, `reqwest`),
//! or SQLite dependencies. Wire-level value types are re-exported from `tdl-protocol`
//! (so this crate links the protocol stack), while `grammers-*` backend types stay
//! private to `tdl-protocol`.

pub mod brand;
mod chunk;
mod config;
mod domain;
mod error;
mod export;
mod links;
mod path;
pub mod tdata;
mod template;
pub mod text;

// Wire-level value types from `tdl-protocol` that other crates import through `tdl-core`
// (no `grammers-*` or backend traits).
pub use tdl_protocol::{
    BIG_FILE_THRESHOLD, ChunkSpec, ONE_MIB, OriginRef, PeerIdKind, PeerRefData, ProxyConfig,
    TakeoutSessionId, validate_download_chunk, validate_upload_part,
};

pub use chunk::{ByteRange, ChunkAlign, ChunkBitmap};
pub use config::{
    AppConfig, AppProfile, DEFAULT_DL_TEMPLATE, Namespace, StorageConfig, StorageKind,
    parse_env_bool, parse_go_duration, read_bounded_ca_pem, redact_url_credentials,
};
pub use domain::{
    MediaDescriptor, TransferId, TransferKind, TransferState, TransferTask, now_unix_ms, unix_time,
};
pub use error::CoreError;
pub use export::ExportStreamParser;
pub use links::{LinkTarget, MessageSourceInput, parse_message_source, parse_peer_url};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use path::rename_noreplace_at;
pub use path::{
    DisplacedFile, SafePath, open_dir_nofollow_deletable, sanitize_filename_component,
    validate_path_segment,
};
pub use tdata::{
    DBI_MTP_AUTHORIZATION, LOCAL_ENCRYPT_SALT_SIZE, TdataAccount, TdataReader, account_data_prefix,
    create_local_key, discover_tdata_paths, encode_tdf_file, encrypt_local, open_tdf_file,
    parse_key_data, tdesktop_file_key,
};
pub use template::{
    CompiledTemplate, FileTemplateContext, TemplateRenderer, format_binary_bytes, tpl_filenamify,
};
pub use text::is_bidi_control;
