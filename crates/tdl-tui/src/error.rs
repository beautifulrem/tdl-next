use thiserror::Error;

/// Exit outcome of a fullscreen TUI session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiExit {
    /// User quit cleanly (`q`).
    Clean,
    /// Terminated via OS signal (`2` for `SIGINT`, `15` for `SIGTERM`).
    Interrupted { signal: i32 },
}

impl TuiExit {
    /// Maps the exit outcome to a POSIX process exit code (`0` for clean, `128 + signal` for signals).
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::Clean => 0,
            Self::Interrupted { signal } => 128 + signal,
        }
    }
}

/// Errors returned by [`crate::run_tui_with_backend`] and terminal lifecycle helpers.
#[derive(Debug, Error)]
pub enum TuiError {
    #[error("standard input/output is not an interactive terminal (TTY)")]
    NotATty,
    #[error("terminal I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("engine error: {0}")]
    Engine(#[from] tdl_engine::EngineError),
    #[error("storage error: {0}")]
    Storage(#[from] tdl_storage::StorageError),
}

#[cfg(test)]
mod tests {
    use super::TuiError;

    #[test]
    fn tui_error_fits_clippy_result_large_err_limit() {
        assert!(std::mem::size_of::<TuiError>() <= 128);
    }
}
