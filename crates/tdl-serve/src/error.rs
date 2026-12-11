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

const _: () = assert!(std::mem::size_of::<ServeError>() <= 128);

impl Clone for ServeError {
    fn clone(&self) -> Self {
        match self {
            Self::Bind { addr, source } => Self::Bind {
                addr: *addr,
                source: clone_io_error(source),
            },
            Self::InvalidConfig(message) => Self::InvalidConfig(message.clone()),
            Self::Engine(error) => Self::Engine(error.clone()),
            Self::Storage(error) => Self::Storage(error.clone()),
            Self::Io(error) => Self::Io(clone_io_error(error)),
            Self::Http(message) => Self::Http(message.clone()),
        }
    }
}

fn clone_io_error(error: &std::io::Error) -> std::io::Error {
    match error.raw_os_error() {
        Some(code) => std::io::Error::from_raw_os_error(code),
        None => std::io::Error::new(error.kind(), error.to_string()),
    }
}
