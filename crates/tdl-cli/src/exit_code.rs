use std::process::ExitCode;

use tdl_core::CoreError;
use tdl_engine::{EngineError, ErrorDiagnostic};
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

    pub(crate) const fn category(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::General => "general",
            Self::Usage => "usage",
            Self::Auth => "auth",
            Self::Network => "network",
            Self::Storage => "storage",
            Self::Integrity => "integrity",
            Self::SigHup | Self::SigInt | Self::SigTerm => "signal",
        }
    }

    /// Emits the structured `--json-errors` record on stderr; the write is best-effort so a
    /// closed reader never changes the exit status.
    pub(crate) fn report_json(
        self,
        code: &str,
        message: &str,
        engine: Option<&EngineError>,
        hint: Option<&str>,
        detail: Option<&str>,
    ) {
        let record = self.error_record(code, message, engine, hint, detail);
        let _ = crate::output::write_stderr_line(&record.to_string());
    }

    /// The structured `--json-errors` record. `retryable`/`retry_after` come from the typed
    /// engine error only, never from the message text or the exit code.
    pub(crate) fn error_record(
        self,
        code: &str,
        message: &str,
        engine: Option<&EngineError>,
        hint: Option<&str>,
        detail: Option<&str>,
    ) -> serde_json::Value {
        let mut record = serde_json::json!({
            "type": "error",
            "schema_version": 1,
            "code": code,
            "category": self.category(),
            "exit_code": self.as_u8(),
            "message": tdl_core::text::sanitize_single_line(message),
            "retryable": engine.is_some_and(EngineError::is_retryable),
        });
        if let Some(seconds) = engine.and_then(retry_after) {
            record["retry_after"] = seconds.into();
        }
        if let Some(EngineError::PlanChanged(changes)) = engine {
            record["message"] = "transfer plan changed".into();
            record["changes"] = changes.clone();
        }
        for (key, text) in [("hint", hint), ("detail", detail)] {
            if let Some(value) = text
                .map(tdl_core::text::sanitize_single_line)
                .filter(|v| !v.is_empty())
            {
                record[key] = value.into();
            }
        }
        record
    }
}

/// Seconds to wait before a retry, if the server asked for a delay.
pub(crate) fn retry_after(err: &EngineError) -> Option<u64> {
    match err {
        EngineError::RateLimited { seconds, .. } => Some(u64::from(*seconds)),
        EngineError::HttpStatus { retry_after, .. } if err.is_retryable() => *retry_after,
        _ => None,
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
            Self::Storage(err) => storage_error_exit(err),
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
        self.engine_error()
            .is_some_and(EngineError::is_connection_failure)
    }

    /// The typed engine error inside this CLI error, unwrapping the serve wrapper too.
    pub(crate) fn engine_error(&self) -> Option<&EngineError> {
        match self {
            Self::Engine(err) => Some(err),
            #[cfg(feature = "serve")]
            Self::Serve(ServeError::Engine(err)) => Some(err),
            _ => None,
        }
    }

    /// Returns a shared plain-language diagnostic view for user-facing CLI rendering.
    pub(crate) fn diagnostic(&self) -> Option<ErrorDiagnostic> {
        if let Some(engine) = self.engine_error() {
            return Some(engine.diagnostic());
        }
        match self {
            Self::Storage(StorageError::Domain(core)) => Some(core_error_diagnostic(core)),
            Self::Storage(err) => Some(EngineError::from(err.clone()).diagnostic()),
            Self::Core(core) => Some(core_error_diagnostic(core)),
            Self::Usage(msg) => Some(ErrorDiagnostic {
                summary: msg.clone(),
                hint: Some("Run with --help to see valid command usage.".to_string()),
                detail: None,
            }),
            #[cfg(feature = "tui")]
            Self::Tui(TuiError::NotATty) => Some(ErrorDiagnostic {
                summary: "Fullscreen TUI requires an interactive terminal".to_string(),
                hint: Some(
                    "Run `tdln tui` in an interactive terminal, or use CLI subcommands instead."
                        .to_string(),
                ),
                detail: None,
            }),
            _ => None,
        }
    }

    pub fn is_silent(&self) -> bool {
        matches!(self, Self::BrokenPipe)
            || matches!(self, Self::Io(e) if e.kind() == std::io::ErrorKind::BrokenPipe)
    }

    /// A stable machine-readable code for `--json-errors`, finer than the exit category
    /// when the error kind is known.
    pub(crate) fn machine_code(&self, exit: CliExit) -> &'static str {
        match self {
            _ if matches!(
                self.engine_error(),
                Some(EngineError::RateLimited { .. })
                    | Some(EngineError::HttpStatus { status: 429, .. })
                    | Some(EngineError::HttpStatus {
                        status: 403,
                        retry_after: Some(_),
                        ..
                    })
            ) =>
            {
                "rate_limited"
            }
            Self::Engine(EngineError::NotFound(_)) => "not_found",
            Self::Engine(EngineError::DiskFull { .. }) => "disk_full",
            Self::Engine(EngineError::InvalidState(..)) => "invalid_state",
            Self::Engine(EngineError::UnsafePath(_)) | Self::Core(CoreError::UnsafePath(_)) => {
                "unsafe_path"
            }
            Self::Engine(EngineError::PermissionDenied(_)) => "permission_denied",
            Self::Engine(EngineError::Policy(_)) => "policy",
            Self::Engine(EngineError::Canceled) => "canceled",
            Self::Engine(EngineError::InvalidPlan(_)) => "invalid_plan",
            Self::Engine(EngineError::PlanChanged(_)) => "plan_changed",
            _ => exit.category(),
        }
    }
}

fn engine_error_exit(err: &EngineError, interrupted_signal: Option<i32>) -> CliExit {
    match err {
        EngineError::Recovery { source, .. } => engine_error_exit(source, interrupted_signal),
        EngineError::Canceled => match interrupted_signal {
            Some(sig) => CliExit::from_signal(sig),
            None => CliExit::General,
        },
        EngineError::InvalidInput(_) | EngineError::InvalidPlan(_) => CliExit::Usage,
        EngineError::PlanChanged(_) => CliExit::General,
        EngineError::AuthError(_) | EngineError::InvalidPassword { .. } => CliExit::Auth,
        EngineError::Protocol(_)
        | EngineError::HttpStatus { .. }
        | EngineError::InvalidResponse(_)
        | EngineError::RateLimited { .. } => CliExit::Network,
        EngineError::Storage(_)
        | EngineError::LocalStoreCorrupted(_)
        | EngineError::UnsupportedSchemaVersion { .. }
        | EngineError::UnsupportedVaultVersion { .. }
        | EngineError::DiskFull { .. }
        | EngineError::Io(_)
        | EngineError::UnsafePath(_)
        | EngineError::PermissionDenied(_)
        | EngineError::Policy(_) => CliExit::Storage,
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

fn core_error_diagnostic(err: &CoreError) -> ErrorDiagnostic {
    match err {
        CoreError::UnsafePath(msg) | CoreError::InvalidFilename(msg) => {
            EngineError::UnsafePath(msg.clone()).diagnostic()
        }
        CoreError::Io(msg) => EngineError::Io(msg.clone()).diagnostic(),
        other => EngineError::InvalidInput(other.to_string()).diagnostic(),
    }
}

#[cfg(feature = "tui")]
pub fn tui_exit_to_cli(exit: TuiExit) -> CliExit {
    match exit {
        TuiExit::Clean => CliExit::Ok,
        TuiExit::Interrupted { signal } => CliExit::from_signal(signal),
    }
}

const _: () = assert!(std::mem::size_of::<CliError>() <= 128);

#[cfg(test)]
mod tests {
    use std::io::{Error as IoError, ErrorKind};

    use super::{CliError, CliExit};
    use tdl_core::{CoreError, TransferId, TransferState};
    use tdl_engine::EngineError;
    use tdl_storage::StorageError;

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
            (
                StorageError::UnsupportedSchemaVersion {
                    found: 5,
                    supported: 4,
                },
                Storage,
            ),
            (StorageError::Sqlite(s()), Storage),
            (StorageError::ActorClosed, Storage),
            (StorageError::SecretStoreUnavailable(s()), Storage),
            (StorageError::SecretNotFound(s()), Auth),
            (StorageError::VaultCorrupted(s()), Storage),
            (StorageError::InvalidVaultFile(s()), Storage),
            (StorageError::UnsupportedVaultVersion { found: 99 }, Storage),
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

    fn engine_table() -> Vec<(EngineError, CliExit)> {
        use CliExit::{Auth, General, Integrity, Network, Storage, Usage};
        vec![
            (EngineError::Canceled, General),
            (EngineError::InvalidInput(s()), Usage),
            (EngineError::InvalidPlan(""), Usage),
            (EngineError::PlanChanged(serde_json::Value::Null), General),
            (EngineError::UnsafePath(s()), Storage),
            (EngineError::NotFound(s()), Integrity),
            (EngineError::PermissionDenied(s()), Storage),
            (EngineError::Policy(s()), Storage),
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
            (
                EngineError::HttpStatus {
                    status: 503,
                    retry_after: Some(3),
                    detail: s(),
                },
                Network,
            ),
            (EngineError::InvalidResponse(s()), Network),
            (EngineError::Storage(s()), Storage),
            (EngineError::LocalStoreCorrupted(s()), Storage),
            (
                EngineError::UnsupportedSchemaVersion {
                    found: 5,
                    supported: 4,
                },
                Storage,
            ),
            (EngineError::UnsupportedVaultVersion { found: 99 }, Storage),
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

    #[test]
    fn retry_hints_follow_typed_errors_not_exit_or_message() {
        let check = |err: CliError, expected: bool, wait: Option<u32>| {
            let exit = err.exit_code(None);
            let record = exit.error_record(
                err.machine_code(exit),
                &err.to_string(),
                err.engine_error(),
                None,
                None,
            );
            assert_eq!(record["retryable"], expected);
            assert_eq!(
                record.get("retry_after").cloned(),
                wait.map(serde_json::Value::from)
            );
            if wait.is_some() {
                assert_eq!(record["code"], "rate_limited");
                assert_eq!(record["exit_code"], 4);
            }
        };
        check(
            CliError::Engine(EngineError::Protocol("timeout".into())),
            true,
            None,
        );
        check(
            CliError::General("rate limited for 30s".into()),
            false,
            None,
        );
        check(CliError::Signal(2), false, None);
        for (seconds, premium) in [(0, false), (37, true)] {
            let error = EngineError::RateLimited { seconds, premium };
            check(CliError::Engine(error.clone()), true, Some(seconds));
            #[cfg(feature = "serve")]
            check(
                CliError::Serve(tdl_serve::ServeError::Engine(error)),
                true,
                Some(seconds),
            );
        }
    }

    #[test]
    fn secret_not_found_through_engine_exits_with_auth_code_and_hint() {
        let engine_err = EngineError::from(StorageError::SecretNotFound("default".into()));
        let cli_err = CliError::Engine(engine_err);
        let exit = cli_err.exit_code(None);
        assert_eq!(exit, CliExit::Auth);
        assert_eq!(exit.as_u8(), 3);

        let diag = cli_err.diagnostic().expect("diagnostic");
        let record = exit.error_record(
            cli_err.machine_code(exit),
            &diag.summary,
            cli_err.engine_error(),
            diag.hint.as_deref(),
            None,
        );
        assert_eq!(record["schema_version"], 1);
        assert_eq!(record["code"], "auth");
        assert_eq!(record["category"], "auth");
        assert_eq!(record["exit_code"], 3);
        assert_eq!(record["retryable"], false);
        assert!(
            record["hint"]
                .as_str()
                .is_some_and(|h| h.contains("tdln login")),
            "expected login hint in JSON error record: {record}"
        );
    }

    #[test]
    fn verbose_json_details_are_optional_and_single_line() {
        let err = EngineError::HttpStatus {
            status: 503,
            retry_after: Some(4),
            detail: "bad\nreply".into(),
        };
        let diag = err.diagnostic();
        for verbose in [false, true] {
            let record = CliExit::Network.error_record(
                "network",
                &diag.summary,
                Some(&err),
                diag.hint.as_deref(),
                diag.verbose_detail(verbose),
            );
            assert_eq!(
                record.get("detail").and_then(|v| v.as_str()),
                verbose.then_some("HTTP 503: bad reply")
            );
            assert_eq!(record["retry_after"], 4);
            assert_eq!(record["retryable"], true);
        }
    }

    #[test]
    fn json_error_records_keep_schema_v1_keys_and_emit_hints() {
        let cases = [
            EngineError::AuthError("namespace 'default' is not signed in".into()),
            EngineError::PermissionDenied("you do not have permission".into()),
            EngineError::RateLimited {
                seconds: 10,
                premium: true,
            },
            EngineError::DiskFull {
                path: "/tmp".into(),
                detail: "no space left".into(),
            },
            EngineError::Policy("read-only".into()),
            EngineError::NotFound("message not found".into()),
            EngineError::Protocol("connection reset".into()),
        ];
        for err in cases {
            let cli_err = CliError::Engine(err);
            let exit = cli_err.exit_code(None);
            let diag = cli_err.diagnostic().expect("diagnostic");
            let record = exit.error_record(
                cli_err.machine_code(exit),
                &diag.summary,
                cli_err.engine_error(),
                diag.hint.as_deref(),
                None,
            );
            assert_eq!(record["type"], "error");
            assert_eq!(record["schema_version"], 1);
            assert!(record["code"].is_string());
            assert!(record["category"].is_string());
            assert!(record["exit_code"].is_u64());
            assert!(record["message"].is_string());
            assert!(record["retryable"].is_boolean());
            assert!(
                record["hint"].as_str().is_some_and(|h| !h.is_empty()),
                "missing hint for {record}"
            );
            assert!(
                !record["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("premium="),
                "internal flag leaked in {record}"
            );
        }
    }

    #[test]
    fn version_mismatch_cli_storage_and_engine_errors_exit_5_with_recover_hint() {
        let storage_cases = [
            StorageError::UnsupportedSchemaVersion {
                found: 5,
                supported: 4,
            },
            StorageError::UnsupportedVaultVersion { found: 99 },
        ];
        for storage_err in storage_cases {
            for cli_err in [
                CliError::Storage(storage_err.clone()),
                CliError::Engine(EngineError::from(storage_err)),
            ] {
                let exit = cli_err.exit_code(None);
                assert_eq!(exit, CliExit::Storage);
                assert_eq!(exit.as_u8(), 5);
                let diag = cli_err.diagnostic().expect("diagnostic");
                let summary_lower = diag.summary.to_ascii_lowercase();
                assert!(
                    !summary_lower.contains("corrupt"),
                    "summary={}",
                    diag.summary
                );
                assert!(
                    !summary_lower.contains("authentication failed"),
                    "summary={}",
                    diag.summary
                );
                let hint = diag.hint.as_deref().expect("hint");
                assert!(hint.contains("Upgrade"), "hint={hint}");
                assert!(hint.contains("tdln recover"), "hint={hint}");
                assert!(!hint.contains("tdln doctor"), "hint={hint}");
            }
        }
    }
}
