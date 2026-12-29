//! Transactional SQLite WAL storage, crash reconciliation, OS keychain/encrypted vault secrets,
//! and native `.backup.tdln` / `.backup.tdln.enc` backup/recovery for TDL Next.
//!
//! Contains zero UI (`clap`, `ratatui`, `crossterm`), HTTP (`axum`, `hyper`, `reqwest`),
//! `libsql`, `openssl`, or `grammers-*` dependencies.

mod backup;
mod chunk_checks;
mod error;
mod fs_sec;
mod handle;
mod migrations;
mod models;
mod path_codec;
mod pool;
mod preflight_reader;
mod queries;
mod reconcile;
mod secrets;
mod writer;

pub use backup::{
    BACKUP_BUNDLE_VERSION, BackupManager, BackupOptions, MAX_BACKUP_UNCOMPRESSED_BYTES,
    NamespaceBackupBundle, NamespaceBackupEntry, QuarantineDir, RecoverReport,
    has_encrypted_backup_magic,
};
pub use chunk_checks::ResumePartError;
pub use error::StorageError;
pub use fs_sec::{
    ensure_secure_dir, open_regular_file_nofollow, open_regular_file_rw_nofollow, open_secure_rw,
    reject_symlink_entry, strip_trailing_for_lstat, try_open_secure_rw, validate_file_target_path,
    verify_strict_db_files,
};
pub use handle::StorageHandle;
pub use migrations::{LATEST_SCHEMA_VERSION, StoragePreflight, inspect_data_dir_preflight};
pub use models::{
    CachedPeerRecord, DcEndpointRecord, NamespaceRecord, ReconcileReport, SessionRevision,
    StorageMetrics, StorageOptions, TaskClaimOutcome, TaskClaimPrecondition, TaskClaimSpec,
    TaskStateUpdateOutcome, TransferHistoryEntry, compute_part_header_crc32,
};
pub use path_codec::{decode_path, encode_path};
#[cfg(unix)]
pub use preflight_reader::init_preflight_reader;
pub use reconcile::try_validate_part_for_resume;
pub use secrets::{
    AccountCredentials, SecretBackendKind, SecretBackendMode, SecretBackendStatus, SecretStore,
    SecretStoreUse, ServeAuthToken,
};
