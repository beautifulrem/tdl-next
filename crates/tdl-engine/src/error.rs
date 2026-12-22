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

    #[error("transfer plan changed during {phase}: {changes}")]
    PlanChanged {
        phase: &'static str,
        changes: serde_json::Value,
    },

    /// Files already published before the download reported an error.
    #[error("{source}")]
    PartialDownload {
        source: Box<Self>,
        summary: Box<crate::DownloadSummary>,
    },

    /// Confirmed effects of an upload that subsequently stopped.
    #[error("{source}")]
    PartialUpload {
        source: Box<Self>,
        summary: Box<crate::UploadSummary>,
    },

    /// Confirmed messages from a checked forward that subsequently stopped.
    #[error("{source}")]
    PartialForward {
        source: Box<Self>,
        summary: Box<crate::ForwardSummary>,
    },

    #[error("path safety violation: {0}")]
    UnsafePath(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("permission denied: {0}")]
    PermissionDenied(String),

    #[error("authentication required or failed: {0}")]
    AuthError(String),

    #[error("invalid 2FA password")]
    InvalidPassword { hint: Option<String> },

    #[error("rate limited for {seconds}s (premium={premium})")]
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
    /// The failure that stopped the transfer, without any attached receipts.
    pub fn underlying(&self) -> &Self {
        let mut error = self;
        while let Self::PartialDownload { source, .. }
        | Self::PartialUpload { source, .. }
        | Self::PartialForward { source, .. } = error
        {
            error = source;
        }
        error
    }

    /// Stable detail shared by process errors and individual transfer outcomes.
    pub fn detail_code(&self) -> Option<&'static str> {
        Some(match self.underlying() {
            Self::InvalidPlan(_) => "invalid_plan",
            Self::PlanChanged { .. } => "plan_changed",
            Self::NotFound(_) => "not_found",
            Self::DiskFull { .. } => "disk_full",
            Self::InvalidState(..) => "invalid_state",
            Self::UnsafePath(_) => "unsafe_path",
            Self::PermissionDenied(_) => "permission_denied",
            Self::Canceled => "canceled",
            Self::RateLimited { .. } => "rate_limited",
            _ => return None,
        })
    }

    pub(crate) fn execution_change(change: serde_json::Value) -> Self {
        Self::PlanChanged {
            phase: "execution",
            changes: serde_json::Value::Array(vec![change]),
        }
    }

    pub(crate) fn transfer_in_progress(id: TransferId) -> Self {
        Self::InvalidInput(format!(
            "task {id} already has an active transfer in progress"
        ))
    }

    /// Returns true if the operation was cooperatively canceled.
    pub fn is_canceled(&self) -> bool {
        matches!(self.underlying(), Self::Canceled)
    }

    /// Returns true if this error represents a transient or rate-limited condition.
    pub fn is_retryable(&self) -> bool {
        match self.underlying() {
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
            StorageError::Canceled => Self::Canceled,
            StorageError::UnsafePath(msg) => Self::UnsafePath(msg),
            StorageError::SecretNotFound(ns) => Self::NotFound(format!("secret for '{ns}'")),
            StorageError::Domain(c) => Self::from(c),
            StorageError::Io(msg) => Self::Io(msg),
            other => Self::Storage(other.to_string()),
        }
    }
}

const _: () = assert!(std::mem::size_of::<EngineError>() <= 128);
