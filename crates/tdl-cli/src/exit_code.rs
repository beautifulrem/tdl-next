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
            // A missing secret means the namespace is not logged in; the engine has no
            // notion of that and reports it as NotFound.
            Self::Storage(StorageError::SecretNotFound(_)) => CliExit::Auth,
            Self::Core(err) => core_error_exit(err),
            Self::Storage(err) => storage_error_exit(err),
            Self::Protocol(err) => protocol_error_exit(err),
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
                TuiError::Io(_) => CliExit::Storage,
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

fn core_error_exit(err: &CoreError) -> CliExit {
    match err {
        CoreError::UnsafePath(_) | CoreError::InvalidFilename(_) | CoreError::Io(_) => {
            CliExit::Storage
        }
        CoreError::InvalidConfig(_)
        | CoreError::InvalidNamespace(_)
        | CoreError::InvalidLink(_)
        | CoreError::TemplateError(_)
        | CoreError::InvalidExport(_)
        | CoreError::TdataError(_)
        | CoreError::InvalidChunkSpec(_)
        | CoreError::InvalidStateTransition { .. } => CliExit::Usage,
    }
}

fn storage_error_exit(err: &StorageError) -> CliExit {
    match err {
        StorageError::Domain(c) => core_error_exit(c),
        StorageError::SecretNotFound(_) => CliExit::Auth,
        _ => CliExit::Storage,
    }
}

fn protocol_error_exit(err: &ProtocolError) -> CliExit {
    match err {
        ProtocolError::FloodWait { .. }
        | ProtocolError::DcFloodWait { .. }
        | ProtocolError::SlowmodeWait { .. }
        | ProtocolError::TakeoutInitDelay { .. }
        | ProtocolError::FileMigrate { .. }
        | ProtocolError::PhoneMigrate { .. }
        | ProtocolError::NetworkMigrate { .. }
        | ProtocolError::UserMigrate { .. }
        | ProtocolError::FileReferenceExpired
        | ProtocolError::CdnRedirect(_)
        | ProtocolError::ProxyError(_)
        | ProtocolError::TransientDisconnect(_)
        | ProtocolError::ProtocolViolation(_) => CliExit::Network,
        ProtocolError::CdnHashMismatch { .. } | ProtocolError::NotFound(_) => CliExit::Integrity,
        ProtocolError::PermissionDenied(_)
        | ProtocolError::ForwardsRestricted
        | ProtocolError::DropAuthorForbidden => CliExit::Storage,
        ProtocolError::AuthKeyDuplicated
        | ProtocolError::SignUpRequired
        | ProtocolError::PasswordRequired { .. }
        | ProtocolError::InvalidCode
        | ProtocolError::InvalidPassword { .. } => CliExit::Auth,
        ProtocolError::InvalidChunkSpec(_)
        | ProtocolError::InvalidLink(_)
        | ProtocolError::InvalidInput(_) => CliExit::Usage,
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
    use std::io::{Error as IoError, ErrorKind};

    use super::{CliError, CliExit};
    use tdl_core::{CoreError, TransferId, TransferState};
    use tdl_engine::EngineError;
    use tdl_protocol::{CdnRedirectInfo, ProtocolError};
    use tdl_storage::StorageError;

    #[test]
    fn cli_error_fits_clippy_result_large_err_limit() {
        assert!(std::mem::size_of::<CliError>() <= 128);
    }

    fn s() -> String {
        "x".to_string()
    }

    fn core_table() -> Vec<(CoreError, CliExit)> {
        use CliExit::{Storage, Usage};
        vec![
            (
                CoreError::InvalidStateTransition { from: s(), to: s() },
                Usage,
            ),
            (CoreError::InvalidChunkSpec(s()), Usage),
            (CoreError::UnsafePath(s()), Storage),
            (CoreError::InvalidFilename(s()), Storage),
            (CoreError::InvalidExport(s()), Usage),
            (CoreError::InvalidLink(s()), Usage),
            (CoreError::InvalidConfig(s()), Usage),
            (CoreError::InvalidNamespace(s()), Usage),
            (CoreError::TemplateError(s()), Usage),
            (CoreError::TdataError(s()), Usage),
            (CoreError::Io(s()), Storage),
        ]
    }

    fn storage_table() -> Vec<(StorageError, CliExit)> {
        use CliExit::{Auth, Storage};
        let mut table = vec![
            (StorageError::UnsafePath(s()), Storage),
            (
                StorageError::InsecurePermissions {
                    path: s(),
                    detail: s(),
                },
                Storage,
            ),
            (StorageError::DatabaseCorrupted(s()), Storage),
            (StorageError::Sqlite(s()), Storage),
            (StorageError::ActorClosed, Storage),
            (StorageError::SecretStoreUnavailable(s()), Storage),
            (StorageError::SecretNotFound(s()), Auth),
            (StorageError::VaultCorrupted(s()), Storage),
            (StorageError::BackupFormat(s()), Storage),
            (StorageError::BackupTooLarge { limit_bytes: 1 }, Storage),
            (StorageError::BackupAuthFailed, Storage),
            (StorageError::Io(s()), Storage),
        ];
        table.extend(
            core_table()
                .into_iter()
                .map(|(err, code)| (StorageError::Domain(err), code)),
        );
        table
    }

    fn protocol_table() -> Vec<(ProtocolError, CliExit)> {
        use CliExit::{Auth, Integrity, Network, Storage, Usage};
        let redirect = CdnRedirectInfo {
            dc_id: 1,
            file_token: Vec::new(),
            encryption_key: [0; 32],
            encryption_iv: [0; 16],
            file_hashes: Vec::new(),
            location: None,
        };
        vec![
            (
                ProtocolError::FloodWait {
                    seconds: 1,
                    premium: false,
                },
                Network,
            ),
            (
                ProtocolError::DcFloodWait {
                    dc_id: 1,
                    seconds: 1,
                    premium: false,
                },
                Network,
            ),
            (ProtocolError::SlowmodeWait { seconds: 1 }, Network),
            (ProtocolError::FileMigrate { dc_id: 1 }, Network),
            (ProtocolError::PhoneMigrate { dc_id: 1 }, Network),
            (ProtocolError::NetworkMigrate { dc_id: 1 }, Network),
            (ProtocolError::UserMigrate { dc_id: 1 }, Network),
            (ProtocolError::FileReferenceExpired, Network),
            (ProtocolError::CdnRedirect(Box::new(redirect)), Network),
            // A CDN chunk whose SHA-256 does not match is an integrity failure.
            (
                ProtocolError::CdnHashMismatch {
                    offset: 0,
                    limit: 1,
                },
                Integrity,
            ),
            (ProtocolError::AuthKeyDuplicated, Auth),
            (ProtocolError::TakeoutInitDelay { seconds: 1 }, Network),
            (ProtocolError::SignUpRequired, Auth),
            (ProtocolError::PasswordRequired { hint: None }, Auth),
            (ProtocolError::InvalidCode, Auth),
            (ProtocolError::InvalidPassword { hint: None }, Auth),
            (ProtocolError::InvalidChunkSpec(s()), Usage),
            (ProtocolError::InvalidLink(s()), Usage),
            (ProtocolError::ProxyError(s()), Network),
            (ProtocolError::TransientDisconnect(s()), Network),
            (ProtocolError::PermissionDenied(s()), Storage),
            (ProtocolError::ForwardsRestricted, Storage),
            (ProtocolError::DropAuthorForbidden, Storage),
            (ProtocolError::NotFound(s()), Integrity),
            // An unclassified HTTP 400 RPC error: the server rejected the input.
            (ProtocolError::InvalidInput(s()), Usage),
            (ProtocolError::ProtocolViolation(s()), Network),
        ]
    }

    fn engine_table() -> Vec<(EngineError, CliExit)> {
        use CliExit::{Auth, General, Integrity, Network, Storage, Usage};
        vec![
            (EngineError::Canceled, General),
            (EngineError::InvalidInput(s()), Usage),
            (EngineError::UnsafePath(s()), Storage),
            (EngineError::NotFound(s()), Integrity),
            (EngineError::PermissionDenied(s()), Storage),
            (EngineError::AuthError(s()), Auth),
            (EngineError::InvalidPassword { hint: None }, Auth),
            (
                EngineError::RateLimited {
                    seconds: 1,
                    premium: false,
                },
                Network,
            ),
            (EngineError::Protocol(s()), Network),
            (EngineError::Storage(s()), Storage),
            (
                EngineError::DiskFull {
                    path: s(),
                    detail: s(),
                },
                Storage,
            ),
            (EngineError::Io(s()), Storage),
            (EngineError::Integrity(s()), Integrity),
            (
                EngineError::InvalidState(TransferId::new(), TransferState::Running),
                Integrity,
            ),
        ]
    }

    /// Every error variant against the exit code `docs/cli.md` gives its category.
    #[test]
    fn every_error_variant_exits_with_its_documented_code() {
        let mut table: Vec<(CliError, CliExit)> = vec![
            (CliError::BrokenPipe, CliExit::Ok),
            (CliError::Signal(1), CliExit::SigHup),
            (CliError::Signal(2), CliExit::SigInt),
            (CliError::Signal(15), CliExit::SigTerm),
            (CliError::Signal(9), CliExit::General),
            (CliError::Usage(s()), CliExit::Usage),
            (CliError::General(s()), CliExit::General),
            (IoError::from(ErrorKind::BrokenPipe).into(), CliExit::Ok),
            (IoError::other("disk").into(), CliExit::Storage),
        ];
        table.extend(core_table().into_iter().map(|(e, c)| (e.into(), c)));
        table.extend(storage_table().into_iter().map(|(e, c)| (e.into(), c)));
        table.extend(protocol_table().into_iter().map(|(e, c)| (e.into(), c)));
        table.extend(engine_table().into_iter().map(|(e, c)| (e.into(), c)));
        #[cfg(feature = "serve")]
        {
            use tdl_serve::ServeError;
            let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 1));
            table.extend([
                (
                    ServeError::Bind {
                        addr,
                        source: IoError::from(ErrorKind::AddrInUse),
                    }
                    .into(),
                    CliExit::Network,
                ),
                (ServeError::InvalidConfig(s()).into(), CliExit::Usage),
                (
                    ServeError::Storage(StorageError::Sqlite(s())).into(),
                    CliExit::Storage,
                ),
                (
                    ServeError::Io(IoError::other("io")).into(),
                    CliExit::Network,
                ),
                (ServeError::Http(s()).into(), CliExit::Network),
            ]);
            table.extend(
                engine_table()
                    .into_iter()
                    .map(|(e, c)| (ServeError::Engine(e).into(), c)),
            );
        }
        #[cfg(feature = "tui")]
        table.push((tdl_tui::TuiError::NotATty.into(), CliExit::Usage));

        let wrong: Vec<String> = table
            .iter()
            .filter(|(err, want)| err.exit_code(None) != *want)
            .map(|(err, want)| format!("{err:?}: got {:?}, want {want:?}", err.exit_code(None)))
            .collect();
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn a_canceled_operation_exits_with_the_signal_that_canceled_it() {
        let canceled = CliError::Engine(EngineError::Canceled);
        assert_eq!(canceled.exit_code(Some(2)), CliExit::SigInt);
        assert_eq!(canceled.exit_code(Some(15)), CliExit::SigTerm);
        assert_eq!(canceled.exit_code(None), CliExit::General);
    }
}
