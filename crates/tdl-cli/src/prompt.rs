use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::atomic::AtomicI32;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tdl_core::text::display_width;
use tdl_engine::{CancelToken, EngineError, TdataAccountSelector, TdataAccountSummary};
use zeroize::Zeroizing;

use crate::cancel::cancel_error;
use crate::exit_code::CliError;
use crate::term::{CursorHideGuard, RawModeGuard};

mod qr;
pub(crate) use qr::QrTerminalRenderer;

/// Returns the number of terminal columns to erase when backspacing `ch`.
fn backspace_erase_cols(ch: char) -> usize {
    let mut tmp = [0u8; 4];
    display_width(ch.encode_utf8(&mut tmp)).max(1)
}

fn map_cancel_err(err: CliError, sig_num: &AtomicI32) -> CliError {
    match err {
        CliError::Engine(EngineError::Canceled) => cancel_error(sig_num),
        other => other,
    }
}

fn write_prompt(text: impl std::fmt::Display) -> io::Result<()> {
    let mut err = io::stderr().lock();
    write!(err, "{text}")?;
    err.flush()
}

fn finish_raw_tty_prompt(raw: RawModeGuard, cursor: Option<CursorHideGuard>) {
    drop(raw);
    drop(cursor);
    let _ = write_prompt('\n');
}

fn next_tty_key(cancel: &CancelToken) -> Result<KeyEvent, CliError> {
    loop {
        if cancel.is_cancelled() {
            return Err(CliError::Engine(EngineError::Canceled));
        }
        let ready = match event::poll(Duration::from_millis(50)) {
            Ok(ready) => ready,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(CliError::Io(err)),
        };
        if !ready {
            continue;
        }
        let ev = match event::read() {
            Ok(ev) => ev,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(CliError::Io(err)),
        };
        let Event::Key(key) = ev else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'C'))
        {
            return Err(CliError::Signal(2));
        }
        return Ok(key);
    }
}

/// One line of prompt input, or `None` on end of input (`Ctrl-D` or a closed pipe).
type PromptLine = Option<Zeroizing<String>>;

fn term_supports_ansi_cursor() -> bool {
    let dumb = std::env::var("TERM")
        .ok()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("dumb"));
    !dumb && crate::style::vt_supported()
}

async fn prompt_input_cancellable(
    prompt: &str,
    echo: bool,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<PromptLine, CliError> {
    if cancel.is_cancelled() {
        return Err(cancel_error(sig_num));
    }
    let _suspend = crate::connecting::suspend();

    if io::stdin().is_terminal() {
        prompt_tty_raw(prompt.to_string(), echo, cancel, sig_num).await
    } else {
        prompt_non_tty_line(prompt, echo, cancel, sig_num).await
    }
}

async fn prompt_tty_raw(
    prompt_owned: String,
    echo: bool,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<PromptLine, CliError> {
    let cancel_token = cancel.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<PromptLine, CliError> {
        let raw = RawModeGuard::enter()?;
        write_prompt(&prompt_owned)?;
        let result = read_tty_line(echo, &cancel_token);
        finish_raw_tty_prompt(raw, None);
        result
    })
    .await
    .map_err(|e| CliError::General(format!("interactive prompt task failed: {e}")))?;
    res.map_err(|e| map_cancel_err(e, sig_num))
}

fn read_tty_line(echo: bool, cancel: &CancelToken) -> Result<PromptLine, CliError> {
    let mut buf = Zeroizing::new(String::with_capacity(256));
    loop {
        let key = next_tty_key(cancel)?;
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if matches!(key.code, KeyCode::Char('d' | 'D')) && buf.is_empty() {
                return Ok(None);
            }
            continue;
        }
        if key.modifiers.contains(KeyModifiers::ALT) {
            continue;
        }
        match key.code {
            KeyCode::Enter => return Ok(Some(buf)),
            KeyCode::Backspace => {
                if let Some(ch) = buf.pop()
                    && echo
                {
                    write_prompt("\x08 \x08".repeat(backspace_erase_cols(ch)))?;
                }
            }
            KeyCode::Char(c) => {
                buf.push(c);
                if echo {
                    write_prompt(c)?;
                }
            }
            KeyCode::Esc if !echo => return Err(CliError::Signal(2)),
            _ => {}
        }
    }
}

async fn prompt_non_tty_line(
    prompt: &str,
    echo: bool,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<PromptLine, CliError> {
    write_prompt(prompt)?;
    // Piped stdin never echoes Enter. End the prompt before any error record, even on cancellation.
    struct EndPrompt;
    impl Drop for EndPrompt {
        fn drop(&mut self) {
            let _ = writeln!(io::stderr().lock());
        }
    }
    let _end = EndPrompt;
    let thread_name = if echo {
        "tdln-prompt-line"
    } else {
        "tdln-prompt-password"
    };
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<PromptLine, CliError>>();
    std::thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            let res = (|| -> Result<PromptLine, CliError> {
                let mut buf = Zeroizing::new(String::with_capacity(256));
                if io::stdin().lock().read_line(&mut buf)? == 0 {
                    return Ok(None);
                }
                while buf.ends_with('\n') || buf.ends_with('\r') {
                    buf.pop();
                }
                Ok(Some(buf))
            })();
            let _ = tx.send(res);
        })?;

    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(cancel_error(sig_num)),
        recv = rx => match recv {
            Ok(res) => res.map_err(|e| map_cancel_err(e, sig_num)),
            Err(_) => Err(CliError::General(
                "interactive prompt thread terminated unexpectedly".to_string(),
            )),
        },
    }
}

/// Prompts for a single line on `stderr` and reads from `stdin` (works in both PTY and pipe),
/// aborting cooperatively when `cancel` is triggered or `Ctrl-C`/`Ctrl-D` is pressed.
pub(crate) async fn prompt_line_cancellable(
    prompt: &str,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<String, CliError> {
    let mut val = prompt_zeroizing_line_cancellable(prompt, cancel, sig_num).await?;
    Ok(std::mem::take(&mut *val))
}

/// Like [`prompt_line_cancellable`], keeping sensitive echoed inputs (e.g. OTP codes) in [`Zeroizing`].
pub(crate) async fn prompt_zeroizing_line_cancellable(
    prompt: &str,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<Zeroizing<String>, CliError> {
    prompt_input_cancellable(prompt, true, cancel, sig_num)
        .await?
        .ok_or_else(|| eof_error("interactive"))
}

fn eof_error(what: &str) -> CliError {
    CliError::Usage(format!("unexpected EOF while reading {what} input"))
}

/// Prompts for a secret/password on `stderr` with terminal echo suppressed on TTYs,
/// aborting cooperatively when `cancel` is triggered or `Ctrl-C`/`Ctrl-D` is pressed.
pub(crate) async fn prompt_password_cancellable(
    prompt: &str,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<Zeroizing<String>, CliError> {
    prompt_input_cancellable(prompt, false, cancel, sig_num)
        .await?
        .ok_or_else(|| eof_error("password"))
}

/// Prompts for a `[y/N]` confirmation on `stderr`, returning `Ok(None)` on end of input
/// (`Ctrl-D` or a closed pipe) and aborting cooperatively when `cancel` is triggered.
pub(crate) async fn prompt_confirm_or_eof_cancellable(
    prompt: &str,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<Option<bool>, CliError> {
    let Some(answer) = prompt_input_cancellable(prompt, true, cancel, sig_num).await? else {
        return Ok(None);
    };
    Ok(Some(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    )))
}

/// Prompts for a `[y/N]` confirmation on `stderr`, answering no on an empty answer or end of
/// input and aborting cooperatively when `cancel` is triggered.
pub(crate) async fn prompt_confirm_cancellable(
    prompt: &str,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<bool, CliError> {
    Ok(prompt_confirm_or_eof_cancellable(prompt, cancel, sig_num)
        .await?
        .unwrap_or(false))
}

fn select_tdata_tty(
    accounts: &[TdataAccountSummary],
    cancel_token: &CancelToken,
) -> Result<TdataAccountSelector, CliError> {
    let cursor = CursorHideGuard::new();
    let raw = RawModeGuard::enter()?;
    let mut selected: usize = 0;

    let draw = |selected: usize, prev_lines: usize| -> Result<usize, CliError> {
        let mut err = io::stderr().lock();
        if prev_lines > 0 {
            write!(
                err,
                "{}\x1b[J",
                crate::output::cursor_up_after_lines(prev_lines)
            )?;
        }
        write!(
            err,
            "Select Telegram Desktop account (Up/Down + Enter):\r\n"
        )?;
        for (i, acc) in accounts.iter().enumerate() {
            let marker = if i == selected { ">" } else { " " };
            write!(
                err,
                "{marker} [{}] user_id={} (dc={}, index={})\r\n",
                i + 1,
                acc.user_id,
                acc.main_dc,
                acc.index
            )?;
        }
        err.flush()?;
        Ok(accounts.len() + 1)
    };

    let mut rendered_lines = draw(selected, 0)?;

    loop {
        let key = match next_tty_key(cancel_token) {
            Ok(key) => key,
            Err(err) => {
                finish_raw_tty_prompt(raw, Some(cursor));
                return Err(err);
            }
        };
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                selected = (selected + 1) % accounts.len();
                rendered_lines = draw(selected, rendered_lines)?;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                selected = (selected + accounts.len() - 1) % accounts.len();
                rendered_lines = draw(selected, rendered_lines)?;
            }
            KeyCode::Enter => return Ok(TdataAccountSelector::ByIndex(accounts[selected].index)),
            KeyCode::Char(c) if c.is_ascii_digit() => {
                if let Some(idx) = c.to_digit(10).map(|d| d as usize)
                    && (1..=accounts.len()).contains(&idx)
                {
                    return Ok(TdataAccountSelector::ByIndex(accounts[idx - 1].index));
                }
            }
            KeyCode::Esc => {
                finish_raw_tty_prompt(raw, Some(cursor));
                return Err(CliError::Signal(2));
            }
            _ => {}
        }
    }
}

/// Interactive account selector for Telegram Desktop `tdata` import with cooperative cancellation.
pub(crate) async fn select_tdata_account_cancellable(
    accounts: &[TdataAccountSummary],
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<TdataAccountSelector, CliError> {
    if accounts.is_empty() {
        return Err(CliError::Usage(
            "no accounts found in Telegram Desktop tdata".to_string(),
        ));
    }
    if cancel.is_cancelled() {
        return Err(cancel_error(sig_num));
    }

    let interactive =
        io::stdin().is_terminal() && io::stderr().is_terminal() && term_supports_ansi_cursor();
    let _suspend = crate::connecting::suspend();

    if !interactive {
        {
            let mut err = io::stderr().lock();
            for (i, acc) in accounts.iter().enumerate() {
                writeln!(
                    err,
                    "  [{}] user_id={} (dc={}, index={})",
                    i + 1,
                    acc.user_id,
                    acc.main_dc,
                    acc.index
                )?;
            }
        }
        let prompt = format!("Select account [1-{}]: ", accounts.len());
        let line = prompt_input_cancellable(&prompt, true, cancel, sig_num).await?;
        return parse_tdata_account_answer(accounts, line.as_deref().map(String::as_str));
    }

    let cancel_token = cancel.clone();
    let accounts_owned = accounts.to_vec();
    let res = tokio::task::spawn_blocking(move || select_tdata_tty(&accounts_owned, &cancel_token))
        .await
        .map_err(|e| CliError::General(format!("interactive prompt task failed: {e}")))?;

    res.map_err(|e| map_cancel_err(e, sig_num))
}

fn parse_tdata_account_answer(
    accounts: &[TdataAccountSummary],
    answer: Option<&str>,
) -> Result<TdataAccountSelector, CliError> {
    let Some(raw) = answer else {
        if accounts.len() == 1 {
            return Ok(TdataAccountSelector::ByIndex(accounts[0].index));
        }
        return Err(CliError::Usage(
            "multiple Telegram Desktop accounts found; pass --account-index or --user-id"
                .to_string(),
        ));
    };
    let answer = raw.trim();
    if answer.is_empty() {
        return Ok(TdataAccountSelector::ByIndex(accounts[0].index));
    }
    let val: i64 = answer
        .parse()
        .map_err(|_| CliError::Usage(format!("invalid account selection '{answer}'")))?;
    Ok(match usize::try_from(val) {
        Ok(n) if (1..=accounts.len()).contains(&n) => {
            TdataAccountSelector::ByIndex(accounts[n - 1].index)
        }
        _ => TdataAccountSelector::ByUserId(val),
    })
}

#[cfg(test)]
mod tests {
    use tdl_engine::{TdataAccountSelector, TdataAccountSummary};

    use super::{backspace_erase_cols, parse_tdata_account_answer};

    #[test]
    fn backspace_erase_cols_handles_ascii_cjk_and_zero_width() {
        assert_eq!(backspace_erase_cols('a'), 1);
        assert_eq!(backspace_erase_cols('中'), 2);
        assert_eq!(backspace_erase_cols('語'), 2);
        assert_eq!(backspace_erase_cols('\u{0301}'), 1);
    }

    #[test]
    fn tdata_non_tty_eof_requires_explicit_selector_when_multiple_accounts_exist() {
        let single = vec![TdataAccountSummary {
            index: 0,
            user_id: 10001,
            main_dc: 1,
            file_key: "key0".to_string(),
        }];
        let multi = vec![
            TdataAccountSummary {
                index: 0,
                user_id: 10001,
                main_dc: 1,
                file_key: "key0".to_string(),
            },
            TdataAccountSummary {
                index: 1,
                user_id: 10002,
                main_dc: 2,
                file_key: "key1".to_string(),
            },
        ];

        assert_eq!(
            parse_tdata_account_answer(&single, None).expect("single account eof"),
            TdataAccountSelector::ByIndex(0)
        );
        let err = parse_tdata_account_answer(&multi, None)
            .expect_err("multi account eof must fail with usage error");
        assert!(
            err.to_string().contains("--account-index") && err.to_string().contains("--user-id"),
            "{err}"
        );
        assert_eq!(
            parse_tdata_account_answer(&multi, Some("")).expect("explicit empty line"),
            TdataAccountSelector::ByIndex(0)
        );
        assert_eq!(
            parse_tdata_account_answer(&multi, Some("2")).expect("choose second"),
            TdataAccountSelector::ByIndex(1)
        );
        assert_eq!(
            parse_tdata_account_answer(&multi, Some("10002")).expect("choose by user id"),
            TdataAccountSelector::ByUserId(10002)
        );
    }
}
