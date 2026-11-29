//! Transactional SQLite WAL storage, crash reconciliation, OS keychain/encrypted vault secrets,
//! and native `.backup.tdln` / `.backup.tdln.enc` backup/recovery for TDL Next.
//!
//! Contains zero UI (`clap`, `ratatui`, `crossterm`), HTTP (`axum`, `hyper`, `reqwest`),
//! `libsql`, `openssl`, or `grammers-*` dependencies.

pub mod backup;
pub mod error;
pub mod fs_sec;
pub mod handle;
pub mod migrations;
pub mod models;
pub mod pool;
mod queries;
pub mod reconcile;
pub mod secrets;
pub mod writer;

pub use backup::{
    BACKUP_BUNDLE_VERSION, BackupManager, BackupOptions, ENCRYPTED_BACKUP_MAGIC,
    MAX_BACKUP_UNCOMPRESSED_BYTES, NamespaceBackupBundle, NamespaceBackupEntry, RecoverReport,
    has_encrypted_backup_magic,
};
pub use error::StorageError;
pub use fs_sec::{
    atomic_write_secure, enforce_db_sidecar_permissions, enforce_secure_file, ensure_secure_dir,
    reject_db_symlinks, reject_symlink_entry, verify_strict_existing_file,
};
pub use handle::StorageHandle;
pub use migrations::LATEST_SCHEMA_VERSION;
pub use models::{
    CachedPeerRecord, ConfigAuditEntry, DcEndpointRecord, NamespaceRecord, ReconcileReport,
    StorageMetrics, StorageOptions, TransferHistoryEntry, compute_part_header_crc32,
};
pub use secrets::{
    AccountCredentials, SecretBackendKind, SecretBackendMode, SecretBackendStatus, SecretStore,
    ServeAuthToken, SessionNonSecretMetadata, rehydrate_session_snapshot, split_session_snapshot,
};
