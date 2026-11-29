use thiserror::Error;

/// Unified error type for `tdl-core` pure-domain operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CoreError {
    #[error("invalid transfer state transition from {from} to {to}")]
    InvalidStateTransition { from: String, to: String },

    #[error("invalid chunk specification: {0}")]
    InvalidChunkSpec(String),

    #[error("unsafe path: {0}")]
    UnsafePath(String),

    #[error("invalid filename: {0}")]
    InvalidFilename(String),

    #[error("invalid export payload: {0}")]
    InvalidExport(String),

    #[error("invalid Telegram link: {0}")]
    InvalidLink(String),

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("invalid namespace: {0}")]
    InvalidNamespace(String),

    #[error("template error: {0}")]
    TemplateError(String),

    #[error("tdata error: {0}")]
    TdataError(String),

    #[error("I/O error: {0}")]
    Io(String),
}

impl From<std::io::Error> for CoreError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl From<tdl_protocol::ProtocolError> for CoreError {
    fn from(err: tdl_protocol::ProtocolError) -> Self {
        match err {
            tdl_protocol::ProtocolError::InvalidChunkSpec(msg) => Self::InvalidChunkSpec(msg),
            tdl_protocol::ProtocolError::InvalidLink(msg) => Self::InvalidLink(msg),
            tdl_protocol::ProtocolError::ProxyError(msg) => Self::InvalidConfig(msg),
            other => Self::InvalidConfig(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CoreError;

    #[test]
    fn core_error_fits_clippy_result_large_err_limit() {
        assert!(std::mem::size_of::<CoreError>() <= 128);
    }
}
