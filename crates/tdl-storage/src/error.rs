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

    #[error("backup format error: {0}")]
    BackupFormat(String),

    #[error("backup archive exceeds maximum uncompressed limit of {limit_bytes} bytes")]
    BackupTooLarge { limit_bytes: usize },

    #[error("backup decryption requires a passphrase or failed authentication")]
    BackupAuthFailed,

    #[error("I/O error: {0}")]
    Io(String),
}

impl From<std::io::Error> for StorageError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl From<rusqlite::Error> for StorageError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::StorageError;

    #[test]
    fn storage_error_fits_clippy_result_large_err_limit() {
        assert!(std::mem::size_of::<StorageError>() <= 128);
    }
}
