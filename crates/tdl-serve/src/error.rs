use std::net::SocketAddr;

use tdl_engine::EngineError;
use tdl_storage::StorageError;
use thiserror::Error;

/// Typed errors returned by `tdl-serve` configuration, startup, authentication, and streaming.
#[derive(Debug, Error)]
pub enum ServeError {
    /// Failed to bind the HTTP listener on `addr`.
    #[error("failed to bind HTTP server on {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },

    /// Invalid server configuration (e.g., non-loopback bind without opt-in, zero limits/timeouts).
    #[error("invalid serve configuration: {0}")]
    InvalidConfig(String),

    /// Authentication setup or token resolution error (never embeds secret material).
    #[error("serve authentication error: {0}")]
    Auth(String),

    /// Underlying transfer engine error.
    #[error(transparent)]
    Engine(#[from] EngineError),

    /// Underlying secret/storage error.
    #[error(transparent)]
    Storage(#[from] StorageError),

    /// I/O error during listener accept, socket transport, or shutdown.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// HTTP protocol, hyper server, or mid-stream error.
    #[error("HTTP serve error: {0}")]
    Http(String),
}
