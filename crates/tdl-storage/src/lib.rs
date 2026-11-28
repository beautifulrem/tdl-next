//! Transactional SQLite WAL storage, crash reconciliation, OS keychain/encrypted vault secrets,
//! and legacy Go `tdl` migration for TDL Next.
//!
//! Contains zero UI (`clap`, `ratatui`, `crossterm`), HTTP (`axum`, `hyper`, `reqwest`),
//! `libsql`, `openssl`, or `grammers-*` dependencies.

pub mod error;
pub mod fs_sec;
pub mod handle;
pub mod legacy;
pub mod migrations;
pub mod models;
pub mod pool;
pub mod reconcile;
pub mod secrets;
pub mod writer;

pub use error::StorageError;
pub use fs_sec::{
    atomic_write_secure, enforce_db_sidecar_permissions, enforce_secure_file, ensure_secure_dir,
    reject_db_symlinks, reject_symlink_entry, verify_strict_existing_file,
};
pub use handle::StorageHandle;
pub use legacy::{
    BackupOptions, BboltReader, LegacyMeta, LegacyMigrator, LegacySourceKind,
    MAX_BACKUP_UNCOMPRESSED_BYTES, MigrationReport, encode_gotd_session, encode_legacy_meta_json,
    parse_gotd_session, parse_legacy_meta_json, read_file_kv,
};
pub use migrations::LATEST_SCHEMA_VERSION;
pub use models::{
    CachedPeerRecord, ConfigAuditEntry, DcEndpointRecord, NamespaceRecord, ReconcileReport,
    StorageMetrics, StorageOptions, TransferHistoryEntry, compute_part_header_crc32,
};
pub use secrets::{
    AccountCredentials, SecretBackendKind, SecretBackendMode, SecretBackendStatus, SecretStore,
    ServeAuthToken, SessionNonSecretMetadata, rehydrate_session_snapshot, split_session_snapshot,
};
