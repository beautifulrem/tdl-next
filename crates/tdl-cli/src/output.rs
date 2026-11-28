use std::io::{self, ErrorKind, IsTerminal, Write};

use serde::Serialize;

use crate::exit_code::CliError;

/// Terminal and stream formatting configuration (`clig.dev` stdout/stderr separation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputConfig {
    pub json: bool,
    pub jsonl: bool,
    pub no_color: bool,
    pub stdout_is_tty: bool,
    pub stderr_is_tty: bool,
    pub term_dumb: bool,
}

impl OutputConfig {
    /// Builds an [`OutputConfig`] from process stdio TTY status and environment variables.
    ///
    /// `NO_COLOR` (when non-empty) strictly overrides `CLICOLOR_FORCE` and `FORCE_COLOR`.
    pub fn detect(json: bool, jsonl: bool, cli_no_color: bool) -> Self {
        Self::detect_with(
            json,
            jsonl,
            cli_no_color,
            io::stdout().is_terminal(),
            io::stderr().is_terminal(),
            |key| std::env::var(key).ok(),
        )
    }

    pub fn detect_with<F>(
        json: bool,
        jsonl: bool,
        cli_no_color: bool,
        stdout_is_tty: bool,
        stderr_is_tty: bool,
        get_env: F,
    ) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let env_no_color = get_env("NO_COLOR").is_some_and(|v| !v.is_empty());
        let term_dumb = get_env("TERM").is_some_and(|v| v.trim().eq_ignore_ascii_case("dumb"));
        Self {
            json,
            jsonl,
            no_color: cli_no_color || env_no_color,
            stdout_is_tty,
            stderr_is_tty,
            term_dumb,
        }
    }

    pub fn color_stderr(&self) -> bool {
        !self.no_color && !self.term_dumb && self.stderr_is_tty
    }

    pub fn color_stdout(&self) -> bool {
        !self.no_color && !self.term_dumb && self.stdout_is_tty && !self.json && !self.jsonl
    }
}

pub fn write_stdout_bytes(bytes: &[u8]) -> Result<(), CliError> {
    let mut out = io::stdout().lock();
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Err(CliError::BrokenPipe),
        Err(e) => Err(CliError::Io(e)),
    }
}

pub fn write_stdout_str(text: &str) -> Result<(), CliError> {
    write_stdout_bytes(text.as_bytes())
}

pub fn write_stdout_line(line: &str) -> Result<(), CliError> {
    let mut buf = String::with_capacity(line.len() + 1);
    buf.push_str(line);
    buf.push('\n');
    write_stdout_bytes(buf.as_bytes())
}

pub fn write_stdout_json_pretty<T: Serialize>(value: &T) -> Result<(), CliError> {
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| CliError::General(format!("failed to serialize JSON output: {e}")))?;
    write_stdout_line(&json)
}

pub fn write_stdout_jsonl_item<T: Serialize>(value: &T) -> Result<(), CliError> {
    let line = serde_json::to_string(value)
        .map_err(|e| CliError::General(format!("failed to serialize JSONL output: {e}")))?;
    write_stdout_line(&line)
}

pub fn write_stderr_line(line: &str) -> Result<(), CliError> {
    let mut err = io::stderr().lock();
    match err
        .write_all(line.as_bytes())
        .and_then(|()| err.write_all(b"\n"))
        .and_then(|()| err.flush())
    {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(CliError::Io(e)),
    }
}

pub fn write_stderr_raw(bytes: &[u8]) {
    let mut err = io::stderr().lock();
    let _ = err.write_all(bytes);
    let _ = err.flush();
}
