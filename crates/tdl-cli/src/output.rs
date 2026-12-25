use std::io::{self, ErrorKind, IsTerminal, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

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

static RUNNING_WRITES: AtomicUsize = AtomicUsize::new(0);
static ENDED_WRITES: AtomicUsize = AtomicUsize::new(0);

/// Runs a write that takes as long as somebody needs to read the output, or for ever if
/// nobody does. After a signal, it has about a second left.
pub(crate) fn blocking_write<T>(write: impl FnOnce() -> T) -> T {
    RUNNING_WRITES.fetch_add(1, Ordering::SeqCst);
    let result = write();
    ENDED_WRITES.fetch_add(1, Ordering::SeqCst);
    RUNNING_WRITES.fetch_sub(1, Ordering::SeqCst);
    result
}

/// Waits for `time` and tells whether one write ran all along, because nobody reads.
pub(crate) async fn is_stuck_for(time: Duration) -> bool {
    let running = || {
        let ended = ENDED_WRITES.load(Ordering::SeqCst);
        (RUNNING_WRITES.load(Ordering::SeqCst) > 0).then_some(ended)
    };
    let write = running();
    tokio::time::sleep(time).await;
    write.is_some() && write == running()
}

/// Writes `bytes` to the command's output stream, first erasing the connect indicator. A
/// closed reader is [`CliError::BrokenPipe`], which ends the command quietly with exit 0.
fn write_out<W: Write>(out: &mut W, bytes: &[u8]) -> Result<(), CliError> {
    crate::connecting::retire();
    written(blocking_write(|| {
        out.write_all(bytes).and_then(|()| out.flush())
    }))
}

fn written(result: io::Result<()>) -> Result<(), CliError> {
    match result {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Err(CliError::BrokenPipe),
        Err(e) => Err(CliError::Io(e)),
    }
}

/// Copies `from` to stdout with the rules of [`write_stdout_bytes`].
pub(crate) fn copy_to_stdout(from: &mut impl io::Read) -> Result<(), CliError> {
    crate::connecting::retire();
    let mut out = io::stdout().lock();
    written(blocking_write(|| {
        io::copy(from, &mut out).and_then(|_| out.flush())
    }))
}

pub(crate) fn write_stdout_bytes(bytes: &[u8]) -> Result<(), CliError> {
    write_out(&mut io::stdout().lock(), bytes)
}

/// Writes `line` and a newline to `out` with the stdout rules of [`write_stdout_bytes`].
pub(crate) fn write_line<W: Write>(out: &mut W, line: &str) -> Result<(), CliError> {
    write_out(out, format!("{line}\n").as_bytes())
}

pub(crate) fn write_stdout_line(line: &str) -> Result<(), CliError> {
    write_line(&mut io::stdout().lock(), line)
}

/// Writes `value` to `out` as a machine-readable result: pretty-printed for `--json`, one
/// compact line otherwise (`--jsonl`).
pub(crate) fn write_json_to<W: Write, T: Serialize>(
    out: &mut W,
    output: &OutputConfig,
    value: &T,
) -> Result<(), CliError> {
    let mut bytes = if output.json {
        serde_json::to_vec_pretty(value)
    } else {
        serde_json::to_vec(value)
    }
    .map_err(|e| CliError::General(format!("failed to serialize JSON output: {e}")))?;
    bytes.push(b'\n');
    write_out(out, &bytes)
}

/// [`write_json_to`] on stdout.
pub(crate) fn write_json<T: Serialize>(output: &OutputConfig, value: &T) -> Result<(), CliError> {
    write_json_to(&mut io::stdout().lock(), output, value)
}

/// Writes `line` and a newline to a diagnostics stream, first erasing the connect
/// indicator; a closed reader is ignored.
pub(crate) fn write_diag_line<W: Write>(err: &mut W, line: &str) -> Result<(), CliError> {
    match write_line(err, line) {
        Err(CliError::BrokenPipe) => Ok(()),
        result => result,
    }
}

pub(crate) fn write_stderr_line(line: &str) -> Result<(), CliError> {
    write_diag_line(&mut io::stderr(), line)
}

/// Moves the cursor to the first of `lines` newline-terminated rows just written.
/// Each trailing newline advances the cursor, including the one after the last row.
pub(crate) fn cursor_up_after_lines(lines: usize) -> String {
    if lines == 0 {
        String::new()
    } else {
        format!("\x1b[{lines}A\r")
    }
}

#[cfg(test)]
mod tests {
    use super::cursor_up_after_lines;

    #[test]
    fn cursor_up_accounts_for_the_trailing_newline() {
        assert_eq!(cursor_up_after_lines(0), "");
        assert_eq!(cursor_up_after_lines(1), "\x1b[1A\r");
        assert_eq!(cursor_up_after_lines(4), "\x1b[4A\r");
    }
}
