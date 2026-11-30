use std::process::ExitCode;

use tdl_core::CoreError;
use tdl_engine::EngineError;
use tdl_protocol::ProtocolError;
#[cfg(feature = "serve")]
use tdl_serve::ServeError;
use tdl_storage::StorageError;
#[cfg(feature = "tui")]
use tdl_tui::{TuiError, TuiExit};
use thiserror::Error;

/// Deterministic process exit codes for `tdln` (`F26`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CliExit {
    Ok = 0,
    General = 1,
    Usage = 2,
    Auth = 3,
    Network = 4,
    Storage = 5,
    Integrity = 6,
    SigHup = 129,
    SigInt = 130,
    SigTerm = 143,
}

impl CliExit {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn into_exit_code(self) -> ExitCode {
        ExitCode::from(self.as_u8())
    }

    pub const fn from_signal(sig: i32) -> Self {
        match sig {
            1 => Self::SigHup,
            2 => Self::SigInt,
            15 => Self::SigTerm,
            _ => Self::General,
        }
    }
}

/// Top-level CLI error type preserving deterministic exit-code mapping.
#[derive(Debug, Error)]
pub enum CliError {
    #[error("broken pipe")]
    BrokenPipe,

    #[error("interrupted by signal {0}")]
    Signal(i32),

    #[error("{0}")]
    Usage(String),

    #[error("{0}")]
    General(String),

    #[error(transparent)]
    Engine(#[from] EngineError),

    #[error(transparent)]
    Core(#[from] CoreError),

    #[error(transparent)]
    Storage(#[from] StorageError),

    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[cfg(feature = "serve")]
    #[error(transparent)]
    Serve(#[from] ServeError),

    #[cfg(feature = "tui")]
    #[error(transparent)]
    Tui(#[from] TuiError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl CliError {
    pub fn exit_code(&self, interrupted_signal: Option<i32>) -> CliExit {
        match self {
            Self::BrokenPipe => CliExit::Ok,
            Self::Signal(sig) => CliExit::from_signal(*sig),
            Self::Usage(_) => CliExit::Usage,
            Self::General(_) => CliExit::General,
            Self::Engine(err) => engine_error_exit(err, interrupted_signal),
            Self::Core(err) => core_error_exit(err),
            Self::Storage(err) => match err {
                StorageError::SecretNotFound(_) => CliExit::Auth,
                StorageError::Domain(c) => core_error_exit(c),
                _ => CliExit::Storage,
            },
            Self::Protocol(err) => match err {
                ProtocolError::AuthKeyDuplicated
                | ProtocolError::SignUpRequired
                | ProtocolError::PasswordRequired { .. }
                | ProtocolError::InvalidCode
                | ProtocolError::InvalidPassword { .. } => CliExit::Auth,
                ProtocolError::InvalidChunkSpec(_) | ProtocolError::InvalidLink(_) => {
                    CliExit::Usage
                }
                ProtocolError::NotFound(_) => CliExit::Integrity,
                ProtocolError::PermissionDenied(_)
                | ProtocolError::ForwardsRestricted
                | ProtocolError::DropAuthorForbidden => CliExit::Storage,
                _ => CliExit::Network,
            },
            #[cfg(feature = "serve")]
            Self::Serve(err) => match err {
                ServeError::Engine(e) => engine_error_exit(e, interrupted_signal),
                ServeError::InvalidConfig(_) => CliExit::Usage,
                ServeError::Storage(_) => CliExit::Storage,
                ServeError::Bind { .. } | ServeError::Io(_) | ServeError::Http(_) => {
                    CliExit::Network
                }
            },
            #[cfg(feature = "tui")]
            Self::Tui(err) => match err {
                TuiError::NotATty => CliExit::Usage,
                TuiError::Engine(e) => engine_error_exit(e, interrupted_signal),
                TuiError::Storage(_) | TuiError::Io(_) => CliExit::Storage,
            },
            Self::Io(err) => {
                if err.kind() == std::io::ErrorKind::BrokenPipe {
                    CliExit::Ok
                } else {
                    CliExit::Storage
                }
            }
        }
    }

    /// Returns `true` when Telegram (or the update host) could not be reached, which is
    /// when naming the connection route helps; rate limits and local bind errors do not qualify.
    pub fn is_connection_failure(&self) -> bool {
        match self {
            Self::Engine(EngineError::Protocol(_)) => true,
            Self::Protocol(err) => matches!(
                err,
                ProtocolError::TransientDisconnect(_) | ProtocolError::ProxyError(_)
            ),
            #[cfg(feature = "serve")]
            Self::Serve(ServeError::Engine(EngineError::Protocol(_))) => true,
            _ => false,
        }
    }

    pub fn is_silent(&self) -> bool {
        matches!(self, Self::BrokenPipe)
            || matches!(self, Self::Io(e) if e.kind() == std::io::ErrorKind::BrokenPipe)
    }
}

fn core_error_exit(err: &CoreError) -> CliExit {
    match err {
        CoreError::UnsafePath(_) | CoreError::InvalidFilename(_) | CoreError::Io(_) => {
            CliExit::Storage
        }
        _ => CliExit::Usage,
    }
}

pub fn engine_error_exit(err: &EngineError, interrupted_signal: Option<i32>) -> CliExit {
    match err {
        EngineError::Canceled => match interrupted_signal {
            Some(sig) => CliExit::from_signal(sig),
            None => CliExit::General,
        },
        EngineError::InvalidInput(_) => CliExit::Usage,
        EngineError::AuthError(_) | EngineError::InvalidPassword { .. } => CliExit::Auth,
        EngineError::Protocol(_) | EngineError::RateLimited { .. } => CliExit::Network,
        EngineError::Storage(_)
        | EngineError::DiskFull { .. }
        | EngineError::Io(_)
        | EngineError::UnsafePath(_)
        | EngineError::PermissionDenied(_) => CliExit::Storage,
        EngineError::Integrity(_) | EngineError::NotFound(_) | EngineError::InvalidState(_, _) => {
            CliExit::Integrity
        }
    }
}

#[cfg(feature = "tui")]
pub fn tui_exit_to_cli(exit: TuiExit) -> CliExit {
    match exit {
        TuiExit::Clean => CliExit::Ok,
        TuiExit::Interrupted { signal } => CliExit::from_signal(signal),
    }
}

#[cfg(test)]
mod tests {
    use super::{CliError, CliExit};
    use tdl_core::CoreError;
    use tdl_storage::StorageError;

    #[test]
    fn cli_error_fits_clippy_result_large_err_limit() {
        assert!(std::mem::size_of::<CliError>() <= 128);
    }

    #[test]
    fn core_error_from_conversion_preserves_exit_codes() {
        let usage = CliError::from(CoreError::InvalidNamespace("bad".into()));
        assert_eq!(usage.exit_code(None), CliExit::Usage);

        let unsafe_path = CliError::from(CoreError::UnsafePath("../escape".into()));
        assert_eq!(unsafe_path.exit_code(None), CliExit::Storage);

        let wrapped_io = CliError::from(StorageError::from(CoreError::Io("disk".into())));
        assert_eq!(wrapped_io.exit_code(None), CliExit::Storage);
    }
}
