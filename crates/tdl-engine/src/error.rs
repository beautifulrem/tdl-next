use tdl_core::{CoreError, TransferId, TransferState};
use tdl_protocol::ProtocolError;
use tdl_storage::StorageError;

/// Typed errors surfaced by the headless transfer engine (`tdl-engine`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    #[error("operation canceled")]
    Canceled,

    #[error("invalid engine input or configuration: {0}")]
    InvalidInput(String),

    #[error("invalid expected plan: {0}")]
    InvalidPlan(&'static str),

    /// A fresh preview differs from the approved plan. Nothing was transferred.
    #[error("transfer plan changed: {}", crate::services::plan::describe_changes(.0))]
    PlanChanged(serde_json::Value),

    #[error("path safety violation: {0}")]
    UnsafePath(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("permission denied: {0}")]
    PermissionDenied(String),

    /// The user's own limits on what `tdln` may do, such as `TDLN_READ_ONLY`.
    #[error("not allowed by the policy: {0}")]
    Policy(String),

    #[error("authentication required or failed: {0}")]
    AuthError(String),

    #[error("invalid 2FA password")]
    InvalidPassword { hint: Option<String> },

    #[error("rate limited for {seconds}s")]
    RateLimited { seconds: u32, premium: bool },

    #[error("network/protocol error: {0}")]
    Protocol(String),

    #[error("network/protocol error: {detail}")]
    HttpStatus {
        status: u16,
        retry_after: Option<u64>,
        detail: String,
    },

    #[error("network/protocol error: {0}")]
    InvalidResponse(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("storage error: {0}")]
    LocalStoreCorrupted(String),

    #[error("{source}. Quarantined files remain at {paths:?}")]
    Recovery {
        source: Box<EngineError>,
        paths: Vec<std::path::PathBuf>,
    },

    #[error(
        "database schema version v{found} is newer than this binary supports (supported: v{supported})"
    )]
    UnsupportedSchemaVersion { found: u32, supported: u32 },

    #[error("unsupported secret vault KDF version {found}")]
    UnsupportedVaultVersion { found: u8 },

    #[error("disk full or insufficient space at '{path}': {detail}")]
    DiskFull { path: String, detail: String },

    #[error("disk I/O error: {0}")]
    Io(String),

    #[error("checksum or integrity verification failed: {0}")]
    Integrity(String),

    #[error("task {0} cannot perform transition in state {1}")]
    InvalidState(TransferId, TransferState),
}

impl EngineError {
    pub(crate) fn transfer_in_progress(id: TransferId) -> Self {
        Self::InvalidInput(format!(
            "task {id} already has an active transfer in progress"
        ))
    }

    /// Returns true if the operation was cooperatively canceled.
    pub fn is_canceled(&self) -> bool {
        matches!(self, Self::Canceled)
            || matches!(self, Self::Recovery { source, .. } if source.is_canceled())
    }

    /// Returns true if this error represents a transient or rate-limited condition.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RateLimited { .. } | Self::Protocol(_) => true,
            Self::HttpStatus {
                status,
                retry_after,
                ..
            } => {
                matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504)
                    || (*status == 403 && retry_after.is_some())
            }
            _ => false,
        }
    }

    /// Maps an `std::io::Error` with explicit path context, preserving `DiskFull` (`ENOSPC`).
    pub fn from_io_with_path(path: impl Into<String>, err: std::io::Error) -> Self {
        Self::classify_io(err, Some(path.into()))
    }

    fn classify_io(err: std::io::Error, path: Option<String>) -> Self {
        if is_disk_full_io(&err) {
            return Self::DiskFull {
                path: path.unwrap_or_else(|| "<unknown>".into()),
                detail: err.to_string(),
            };
        }
        let message = match path {
            Some(path) => format!("{path}: {err}"),
            None => err.to_string(),
        };
        match err.kind() {
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied(message),
            _ => Self::Io(message),
        }
    }
}

fn is_disk_full_io(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::StorageFull {
        return true;
    }
    #[cfg(unix)]
    if err.raw_os_error() == Some(28) {
        return true;
    }
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(39 | 112)) {
        return true;
    }
    false
}

impl From<std::io::Error> for EngineError {
    fn from(err: std::io::Error) -> Self {
        Self::classify_io(err, None)
    }
}

impl From<CoreError> for EngineError {
    fn from(err: CoreError) -> Self {
        match err {
            CoreError::UnsafePath(msg) | CoreError::InvalidFilename(msg) => Self::UnsafePath(msg),
            CoreError::InvalidConfig(msg)
            | CoreError::InvalidNamespace(msg)
            | CoreError::InvalidLink(msg)
            | CoreError::TemplateError(msg)
            | CoreError::InvalidExport(msg)
            | CoreError::TdataError(msg)
            | CoreError::InvalidChunkSpec(msg) => Self::InvalidInput(msg),
            CoreError::InvalidStateTransition { from, to } => {
                Self::InvalidInput(format!("invalid state transition from {from} to {to}"))
            }
            CoreError::Io(msg) => Self::Io(msg),
        }
    }
}

impl From<ProtocolError> for EngineError {
    fn from(err: ProtocolError) -> Self {
        match err {
            ProtocolError::FloodWait { seconds, premium }
            | ProtocolError::DcFloodWait {
                seconds, premium, ..
            } => Self::RateLimited { seconds, premium },
            ProtocolError::SlowmodeWait { seconds }
            | ProtocolError::TakeoutInitDelay { seconds } => Self::RateLimited {
                seconds,
                premium: false,
            },
            ProtocolError::CdnHashMismatch { .. } => Self::Integrity(err.to_string()),
            ProtocolError::PermissionDenied(msg) => Self::PermissionDenied(msg),
            ProtocolError::ForwardsRestricted => {
                Self::PermissionDenied("chat forwards restricted".to_string())
            }
            ProtocolError::DropAuthorForbidden => {
                Self::PermissionDenied("drop author forbidden when forwarding".to_string())
            }
            ProtocolError::NotFound(msg) => Self::NotFound(msg),
            ProtocolError::AuthKeyDuplicated
            | ProtocolError::AuthKeyUnregistered
            | ProtocolError::SignUpRequired
            | ProtocolError::PasswordRequired
            | ProtocolError::InvalidCode => Self::AuthError(err.to_string()),
            ProtocolError::InvalidPassword { hint } => Self::InvalidPassword { hint },
            ProtocolError::InvalidChunkSpec(msg)
            | ProtocolError::InvalidLink(msg)
            | ProtocolError::InvalidInput(msg) => Self::InvalidInput(msg),
            ProtocolError::FileMigrate { .. }
            | ProtocolError::PhoneMigrate { .. }
            | ProtocolError::NetworkMigrate { .. }
            | ProtocolError::UserMigrate { .. }
            | ProtocolError::FileReferenceExpired
            | ProtocolError::CdnRedirect(_)
            | ProtocolError::ProxyError(_)
            | ProtocolError::TransientDisconnect(_)
            | ProtocolError::ProtocolViolation(_) => Self::Protocol(err.to_string()),
        }
    }
}

impl From<StorageError> for EngineError {
    fn from(err: StorageError) -> Self {
        match err {
            StorageError::UnsafePath(msg) => Self::UnsafePath(msg),
            StorageError::SecretNotFound(ns) => {
                Self::AuthError(format!("namespace '{ns}' is not signed in"))
            }
            StorageError::Domain(c) => Self::from(c),
            StorageError::Io(msg) => Self::Io(msg),
            err @ (StorageError::DatabaseCorrupted(_) | StorageError::InvalidVaultFile(_)) => {
                Self::LocalStoreCorrupted(err.to_string())
            }
            StorageError::UnsupportedSchemaVersion { found, supported } => {
                Self::UnsupportedSchemaVersion { found, supported }
            }
            StorageError::UnsupportedVaultVersion { found } => {
                Self::UnsupportedVaultVersion { found }
            }
            other => Self::Storage(other.to_string()),
        }
    }
}

const _: () = assert!(std::mem::size_of::<EngineError>() <= 128);
