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
        let env_no_color = tdl_core::brand::no_color(get_env("NO_COLOR").as_deref());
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

/// Writes `bytes` to the command's output stream, first erasing the connect indicator. A
/// closed reader is [`CliError::BrokenPipe`], which ends the command quietly with exit 0.
fn write_out<W: Write>(out: &mut W, bytes: &[u8]) -> Result<(), CliError> {
    crate::connecting::retire();
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Err(CliError::BrokenPipe),
        Err(e) => Err(CliError::Io(e)),
    }
}

pub fn write_stdout_bytes(bytes: &[u8]) -> Result<(), CliError> {
    write_out(&mut io::stdout().lock(), bytes)
}

pub fn write_stdout_str(text: &str) -> Result<(), CliError> {
    write_stdout_bytes(text.as_bytes())
}

/// Writes `line` and a newline to `out` with the stdout rules of [`write_stdout_bytes`].
pub fn write_line<W: Write>(out: &mut W, line: &str) -> Result<(), CliError> {
    write_out(out, format!("{line}\n").as_bytes())
}

pub fn write_stdout_line(line: &str) -> Result<(), CliError> {
    write_line(&mut io::stdout().lock(), line)
}

/// Writes `value` to `out` as a machine-readable result: pretty-printed for `--json`, one
/// compact line otherwise (`--jsonl`).
pub fn write_json_to<W: Write, T: Serialize>(
    out: &mut W,
    output: &OutputConfig,
    value: &T,
) -> Result<(), CliError> {
    let text = if output.json {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    }
    .map_err(|e| CliError::General(format!("failed to serialize JSON output: {e}")))?;
    write_line(out, &text)
}

/// [`write_json_to`] on stdout.
pub fn write_json<T: Serialize>(output: &OutputConfig, value: &T) -> Result<(), CliError> {
    write_json_to(&mut io::stdout().lock(), output, value)
}

fn write_diag_line_raw<W: Write>(err: &mut W, line: &str) -> Result<(), CliError> {
    match err
        .write_all(format!("{line}\n").as_bytes())
        .and_then(|()| err.flush())
    {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(CliError::Io(e)),
    }
}

/// Writes `line` and a newline to a diagnostics stream, first erasing the connect
/// indicator; a closed reader is ignored.
pub fn write_diag_line<W: Write>(err: &mut W, line: &str) -> Result<(), CliError> {
    crate::connecting::retire();
    write_diag_line_raw(err, line)
}

pub fn write_stderr_line(line: &str) -> Result<(), CliError> {
    crate::connecting::retire();
    write_diag_line_raw(&mut io::stderr().lock(), line)
}

/// Moves the cursor to the first of `lines` newline-terminated rows just written.
/// The cursor is already on the row after the final newline, so it moves up `lines - 1`.
pub(crate) fn cursor_up_after_lines(lines: usize) -> String {
    if lines == 0 {
        String::new()
    } else {
        format!("\x1b[{}A\r", lines - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::cursor_up_after_lines;

    #[test]
    fn cursor_up_accounts_for_the_trailing_newline() {
        assert_eq!(cursor_up_after_lines(0), "");
        assert_eq!(cursor_up_after_lines(1), "\x1b[0A\r");
        assert_eq!(cursor_up_after_lines(4), "\x1b[3A\r");
    }
}
