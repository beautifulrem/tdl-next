use thiserror::Error;

/// Unified error type for `tdl-storage` operations.
///
/// Never embeds raw secret material (`auth_key`, `api_hash`, passphrases, or tokens).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StorageError {
    #[error("unsafe filesystem path: {0}")]
    UnsafePath(String),

    #[error("insecure file permissions on {path}: {detail}")]
    InsecurePermissions { path: String, detail: String },

    #[error("database integrity check failed: {0}")]
    DatabaseCorrupted(String),

    #[error(
        "database schema version v{found} is newer than this binary supports (supported: v{supported})"
    )]
    UnsupportedSchemaVersion { found: u32, supported: u32 },

    #[error("SQLite error: {0}")]
    Sqlite(String),

    #[error("storage writer actor unavailable")]
    ActorClosed,

    #[error("invalid transfer state or domain data: {0}")]
    Domain(#[from] tdl_core::CoreError),

    #[error("secret store unavailable: {0}")]
    SecretStoreUnavailable(String),

    #[error("secret not found for namespace '{0}'")]
    SecretNotFound(String),

    #[error("secret vault corrupted or authentication failed: {0}")]
    VaultCorrupted(String),

    /// A structural file error, distinct from a missing or incorrect key.
    #[error("invalid vault file: {0}")]
    InvalidVaultFile(String),

    #[error("unsupported secret vault KDF version {found}")]
    UnsupportedVaultVersion { found: u8 },

    #[error("backup format error: {0}")]
    BackupFormat(String),

    #[error("backup archive exceeds maximum uncompressed limit of {limit_bytes} bytes")]
    BackupTooLarge { limit_bytes: usize },

    #[error("backup decryption requires a passphrase or failed authentication")]
    BackupAuthFailed,

    #[error("I/O error: {0}")]
    Io(String),
}

impl StorageError {
    /// Keep the original error category when compensation succeeded. If it
    /// failed, callers must know the credentials may be out of sync with SQLite.
    pub(crate) fn with_secret_rollback(self, rollback: Result<(), Self>) -> Self {
        match rollback {
            Ok(()) => self,
            Err(err) => {
                tracing::warn!(error = %err, "secret store rollback failed");
                Self::SecretStoreUnavailable(format!(
                    "{self}; secret store rollback also failed: {err}"
                ))
            }
        }
    }
}

impl From<std::io::Error> for StorageError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl From<rusqlite::Error> for StorageError {
    fn from(err: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
        match err.sqlite_error_code() {
            Some(DatabaseCorrupt | NotADatabase) => Self::DatabaseCorrupted(err.to_string()),
            _ => Self::Sqlite(err.to_string()),
        }
    }
}

const _: () = assert!(std::mem::size_of::<StorageError>() <= 128);
