use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use qrcode::QrCode;
use qrcode::render::unicode;
use tdl_core::text::display_width;
use tdl_engine::{CancelToken, EngineError, TdataAccountSelector, TdataAccountSummary};
use zeroize::Zeroizing;

use crate::commands::interrupted_signal;
use crate::exit_code::CliError;

static PROMPT_PANIC_HOOK_ONCE: Once = Once::new();
static PROMPT_RAW_ACTIVE: AtomicBool = AtomicBool::new(false);
static PROMPT_CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);

fn install_prompt_panic_hook() {
    PROMPT_PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if PROMPT_RAW_ACTIVE.swap(false, Ordering::AcqRel) {
                let _ = terminal::disable_raw_mode();
            }
            if PROMPT_CURSOR_HIDDEN.swap(false, Ordering::AcqRel) {
                let mut err = io::stderr().lock();
                let _ = err.write_all(b"\x1b[?25h");
                let _ = err.flush();
            }
            prev(info);
        }));
    });
}

/// Returns the number of terminal columns to erase when backspacing `ch`.
fn backspace_erase_cols(ch: char) -> usize {
    let mut tmp = [0u8; 4];
    display_width(ch.encode_utf8(&mut tmp)).max(1)
}

/// RAII guard that disables raw mode unconditionally on drop and panic.
struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    fn enter() -> Result<Self, CliError> {
        install_prompt_panic_hook();
        terminal::enable_raw_mode()?;
        PROMPT_RAW_ACTIVE.store(true, Ordering::Release);
        Ok(Self { active: true })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            PROMPT_RAW_ACTIVE.store(false, Ordering::Release);
            let _ = terminal::disable_raw_mode();
        }
    }
}

/// RAII guard that hides the terminal cursor on `stderr` and restores it on drop and panic.
#[derive(Debug)]
struct CursorHideGuard {
    active: bool,
}

impl CursorHideGuard {
    fn new(is_tty: bool) -> Self {
        if is_tty {
            install_prompt_panic_hook();
            PROMPT_CURSOR_HIDDEN.store(true, Ordering::Release);
            let mut err = io::stderr().lock();
            let _ = err.write_all(b"\x1b[?25l");
            let _ = err.flush();
        }
        Self { active: is_tty }
    }
}

impl Drop for CursorHideGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            PROMPT_CURSOR_HIDDEN.store(false, Ordering::Release);
            let mut err = io::stderr().lock();
            let _ = err.write_all(b"\x1b[?25h");
            let _ = err.flush();
        }
    }
}

fn cancelled_cli_error(sig_num: &AtomicI32) -> CliError {
    if let Some(sig) = interrupted_signal(sig_num) {
        CliError::Signal(sig)
    } else {
        CliError::Engine(EngineError::Canceled)
    }
}

fn map_cancel_err(err: CliError, sig_num: &AtomicI32) -> CliError {
    match err {
        CliError::Engine(EngineError::Canceled) => cancelled_cli_error(sig_num),
        other => other,
    }
}

/// Prompts for a single line on `stderr` and reads from `stdin` (works in both PTY and pipe),
/// aborting cooperatively when `cancel` is triggered or `Ctrl-C`/`Ctrl-D` is pressed.
pub async fn prompt_line_cancellable(
    prompt: &str,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<String, CliError> {
    if cancel.is_cancelled() {
        return Err(cancelled_cli_error(sig_num));
    }

    let prompt_owned = prompt.to_string();

    if io::stdin().is_terminal() {
        let cancel_token = cancel.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<String, CliError> {
            let raw = RawModeGuard::enter()?;
            {
                let mut err = io::stderr().lock();
                err.write_all(prompt_owned.as_bytes())?;
                err.flush()?;
            }
            let mut buf = String::new();
            loop {
                if cancel_token.is_cancelled() {
                    drop(raw);
                    let mut err = io::stderr().lock();
                    let _ = err.write_all(b"\n");
                    let _ = err.flush();
                    return Err(CliError::Engine(EngineError::Canceled));
                }
                if !event::poll(Duration::from_millis(50))? {
                    continue;
                }
                match event::read()? {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        if key.modifiers.contains(KeyModifiers::CONTROL) {
                            match key.code {
                                KeyCode::Char('c' | 'C') => {
                                    drop(raw);
                                    let mut err = io::stderr().lock();
                                    let _ = err.write_all(b"\n");
                                    let _ = err.flush();
                                    return Err(CliError::Signal(2));
                                }
                                KeyCode::Char('d' | 'D') if buf.is_empty() => {
                                    drop(raw);
                                    let mut err = io::stderr().lock();
                                    let _ = err.write_all(b"\n");
                                    let _ = err.flush();
                                    return Err(CliError::Usage(
                                        "unexpected EOF while reading interactive input"
                                            .to_string(),
                                    ));
                                }
                                _ => {}
                            }
                            continue;
                        }
                        if key.modifiers.contains(KeyModifiers::ALT) {
                            continue;
                        }
                        match key.code {
                            KeyCode::Enter => {
                                drop(raw);
                                let mut err = io::stderr().lock();
                                let _ = err.write_all(b"\n");
                                let _ = err.flush();
                                return Ok(buf);
                            }
                            KeyCode::Backspace => {
                                if let Some(ch) = buf.pop() {
                                    let cols = backspace_erase_cols(ch);
                                    let mut err = io::stderr().lock();
                                    for _ in 0..cols {
                                        let _ = err.write_all(b"\x08 \x08");
                                    }
                                    let _ = err.flush();
                                }
                            }
                            KeyCode::Char(c) => {
                                buf.push(c);
                                let mut encoded = [0u8; 4];
                                let bytes = c.encode_utf8(&mut encoded).as_bytes();
                                let mut err = io::stderr().lock();
                                err.write_all(bytes)?;
                                err.flush()?;
                            }
                            _ => {}
                        }
                    }
                    Event::Paste(text) => {
                        let cleaned: String =
                            text.chars().filter(|&c| c != '\r' && c != '\n').collect();
                        if !cleaned.is_empty() {
                            buf.push_str(&cleaned);
                            let mut err = io::stderr().lock();
                            err.write_all(cleaned.as_bytes())?;
                            err.flush()?;
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .map_err(|e| CliError::General(format!("interactive prompt task failed: {e}")))?;

        res.map_err(|e| map_cancel_err(e, sig_num))
    } else {
        {
            let mut err = io::stderr().lock();
            err.write_all(prompt_owned.as_bytes())?;
            err.flush()?;
        }
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<String, CliError>>();
        std::thread::Builder::new()
            .name("tdln-prompt-line".to_string())
            .spawn(move || {
                let res = (|| -> Result<String, CliError> {
                    let mut buf = String::new();
                    let mut stdin = io::stdin().lock();
                    let n = stdin.read_line(&mut buf)?;
                    if n == 0 && buf.is_empty() {
                        return Err(CliError::Usage(
                            "unexpected EOF while reading interactive input".to_string(),
                        ));
                    }
                    while buf.ends_with('\n') || buf.ends_with('\r') {
                        buf.pop();
                    }
                    Ok(buf)
                })();
                let _ = tx.send(res);
            })?;

        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(cancelled_cli_error(sig_num)),
            recv = rx => match recv {
                Ok(res) => res.map_err(|e| map_cancel_err(e, sig_num)),
                Err(_) => Err(CliError::General(
                    "interactive prompt thread terminated unexpectedly".to_string(),
                )),
            },
        }
    }
}

/// Prompts for a secret/password on `stderr` with terminal echo suppressed on TTYs,
/// aborting cooperatively when `cancel` is triggered or `Ctrl-C`/`Ctrl-D` is pressed.
pub async fn prompt_password_cancellable(
    prompt: &str,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<Zeroizing<String>, CliError> {
    if cancel.is_cancelled() {
        return Err(cancelled_cli_error(sig_num));
    }

    let prompt_owned = prompt.to_string();

    if io::stdin().is_terminal() {
        let cancel_token = cancel.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<Zeroizing<String>, CliError> {
            let raw = RawModeGuard::enter()?;
            {
                let mut err = io::stderr().lock();
                err.write_all(prompt_owned.as_bytes())?;
                err.flush()?;
            }
            let mut pwd = Zeroizing::new(String::new());
            loop {
                if cancel_token.is_cancelled() {
                    drop(raw);
                    let mut err = io::stderr().lock();
                    let _ = err.write_all(b"\n");
                    let _ = err.flush();
                    return Err(CliError::Engine(EngineError::Canceled));
                }
                if !event::poll(Duration::from_millis(50))? {
                    continue;
                }
                match event::read()? {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        if key.modifiers.contains(KeyModifiers::CONTROL) {
                            match key.code {
                                KeyCode::Char('c' | 'C') => {
                                    drop(raw);
                                    let mut err = io::stderr().lock();
                                    let _ = err.write_all(b"\n");
                                    let _ = err.flush();
                                    return Err(CliError::Signal(2));
                                }
                                KeyCode::Char('d' | 'D') if pwd.is_empty() => {
                                    drop(raw);
                                    let mut err = io::stderr().lock();
                                    let _ = err.write_all(b"\n");
                                    let _ = err.flush();
                                    return Err(CliError::Usage(
                                        "unexpected EOF while reading interactive input"
                                            .to_string(),
                                    ));
                                }
                                _ => {}
                            }
                            continue;
                        }
                        if key.modifiers.contains(KeyModifiers::ALT) {
                            continue;
                        }
                        match key.code {
                            KeyCode::Enter => {
                                drop(raw);
                                let mut err = io::stderr().lock();
                                let _ = err.write_all(b"\n");
                                let _ = err.flush();
                                return Ok(pwd);
                            }
                            KeyCode::Backspace => {
                                pwd.pop();
                            }
                            KeyCode::Char(c) => {
                                pwd.push(c);
                            }
                            KeyCode::Esc => {
                                drop(raw);
                                let mut err = io::stderr().lock();
                                let _ = err.write_all(b"\n");
                                let _ = err.flush();
                                return Err(CliError::Signal(2));
                            }
                            _ => {}
                        }
                    }
                    Event::Paste(text) => {
                        for ch in text.chars().filter(|&c| c != '\r' && c != '\n') {
                            pwd.push(ch);
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .map_err(|e| CliError::General(format!("interactive prompt task failed: {e}")))?;

        res.map_err(|e| map_cancel_err(e, sig_num))
    } else {
        {
            let mut err = io::stderr().lock();
            err.write_all(prompt_owned.as_bytes())?;
            err.flush()?;
        }
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<Zeroizing<String>, CliError>>();
        std::thread::Builder::new()
            .name("tdln-prompt-password".to_string())
            .spawn(move || {
                let res = (|| -> Result<Zeroizing<String>, CliError> {
                    let mut buf = Zeroizing::new(String::new());
                    let mut stdin = io::stdin().lock();
                    let n = stdin.read_line(&mut buf)?;
                    if n == 0 && buf.is_empty() {
                        return Err(CliError::Usage(
                            "unexpected EOF while reading password input".to_string(),
                        ));
                    }
                    while buf.ends_with('\n') || buf.ends_with('\r') {
                        buf.pop();
                    }
                    Ok(buf)
                })();
                let _ = tx.send(res);
            })?;

        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(cancelled_cli_error(sig_num)),
            recv = rx => match recv {
                Ok(res) => res.map_err(|e| map_cancel_err(e, sig_num)),
                Err(_) => Err(CliError::General(
                    "interactive prompt thread terminated unexpectedly".to_string(),
                )),
            },
        }
    }
}

/// Prompts for a yes/no confirmation (`[y/N]` or `[Y/n]`) on `stderr`,
/// aborting cooperatively when `cancel` is triggered.
pub async fn prompt_confirm_cancellable(
    prompt: &str,
    default_yes: bool,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<bool, CliError> {
    let answer = prompt_line_cancellable(prompt, cancel, sig_num).await?;
    let trimmed = answer.trim();
    if trimmed.is_empty() {
        return Ok(default_yes);
    }
    Ok(matches!(trimmed.to_ascii_lowercase().as_str(), "y" | "yes"))
}

/// Interactive account selector for Telegram Desktop `tdata` import with cooperative cancellation.
pub async fn select_tdata_account_cancellable(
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
        return Err(cancelled_cli_error(sig_num));
    }

    let accounts_owned = accounts.to_vec();
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();

    if !interactive {
        {
            let mut err = io::stderr().lock();
            for (i, acc) in accounts_owned.iter().enumerate() {
                writeln!(
                    err,
                    "  [{}] user_id={} (dc={}, index={})",
                    i + 1,
                    acc.user_id,
                    acc.main_dc,
                    acc.index
                )?;
            }
            writeln!(err, "Select account [1-{}]: ", accounts_owned.len())?;
            err.flush()?;
        }

        let (tx, rx) = tokio::sync::oneshot::channel::<Result<TdataAccountSelector, CliError>>();
        std::thread::Builder::new()
            .name("tdln-prompt-tdata".to_string())
            .spawn(move || {
                let res = (|| -> Result<TdataAccountSelector, CliError> {
                    let mut buf = String::new();
                    let mut stdin = io::stdin().lock();
                    let n = stdin.read_line(&mut buf)?;
                    if n == 0 || buf.trim().is_empty() {
                        return Ok(TdataAccountSelector::ByIndex(accounts_owned[0].index));
                    }
                    let val: i64 = buf.trim().parse().map_err(|_| {
                        CliError::Usage(format!("invalid account selection '{}'", buf.trim()))
                    })?;
                    if val >= 1
                        && usize::try_from(val)
                            .ok()
                            .is_some_and(|idx| idx <= accounts_owned.len())
                    {
                        let idx = (val - 1) as usize;
                        return Ok(TdataAccountSelector::ByIndex(accounts_owned[idx].index));
                    }
                    Ok(TdataAccountSelector::ByUserId(val))
                })();
                let _ = tx.send(res);
            })?;

        return tokio::select! {
            biased;
            () = cancel.cancelled() => Err(cancelled_cli_error(sig_num)),
            recv = rx => match recv {
                Ok(res) => res.map_err(|e| map_cancel_err(e, sig_num)),
                Err(_) => Err(CliError::General(
                    "interactive prompt thread terminated unexpectedly".to_string(),
                )),
            },
        };
    }

    let cancel_token = cancel.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<TdataAccountSelector, CliError> {
        let cursor = CursorHideGuard::new(true);
        let raw = RawModeGuard::enter()?;
        let mut selected: usize = 0;
        let mut rendered_lines: usize = 0;

        let draw = |selected: usize, prev_lines: usize| -> Result<usize, CliError> {
            let mut err = io::stderr().lock();
            if prev_lines > 0 {
                write!(err, "\x1b[{prev_lines}A\r\x1b[J")?;
            }
            write!(
                err,
                "Select Telegram Desktop account (Up/Down + Enter):\r\n"
            )?;
            for (i, acc) in accounts_owned.iter().enumerate() {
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
            Ok(accounts_owned.len() + 1)
        };

        rendered_lines = draw(selected, rendered_lines)?;

        loop {
            if cancel_token.is_cancelled() {
                drop(raw);
                drop(cursor);
                let mut err = io::stderr().lock();
                let _ = err.write_all(b"\n");
                let _ = err.flush();
                return Err(CliError::Engine(EngineError::Canceled));
            }
            if !event::poll(Duration::from_millis(50))? {
                continue;
            }
            if let Event::Key(key) = event::read()?
                && key.kind != KeyEventKind::Release
            {
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('c' | 'C'))
                {
                    drop(raw);
                    drop(cursor);
                    let mut err = io::stderr().lock();
                    let _ = err.write_all(b"\n");
                    let _ = err.flush();
                    return Err(CliError::Signal(2));
                }
                match key.code {
                    KeyCode::Down | KeyCode::Char('j') => {
                        selected = (selected + 1) % accounts_owned.len();
                        rendered_lines = draw(selected, rendered_lines)?;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        selected = (selected + accounts_owned.len() - 1) % accounts_owned.len();
                        rendered_lines = draw(selected, rendered_lines)?;
                    }
                    KeyCode::Enter => {
                        drop(raw);
                        drop(cursor);
                        return Ok(TdataAccountSelector::ByIndex(
                            accounts_owned[selected].index,
                        ));
                    }
                    KeyCode::Char(c) if c.is_ascii_digit() => {
                        if let Some(d) = c.to_digit(10) {
                            let idx = d as usize;
                            if (1..=accounts_owned.len()).contains(&idx) {
                                drop(raw);
                                drop(cursor);
                                return Ok(TdataAccountSelector::ByIndex(
                                    accounts_owned[idx - 1].index,
                                ));
                            }
                        }
                    }
                    KeyCode::Esc => {
                        drop(raw);
                        drop(cursor);
                        return Err(CliError::Signal(2));
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .map_err(|e| CliError::General(format!("interactive prompt task failed: {e}")))?;

    res.map_err(|e| map_cancel_err(e, sig_num))
}

/// Renders QR login tokens smoothly in place on `stderr` without entering alternate screen.
#[derive(Debug)]
pub struct QrTerminalRenderer {
    is_tty: bool,
    prev_lines: usize,
    _cursor: CursorHideGuard,
}

impl QrTerminalRenderer {
    pub fn new(is_tty: bool) -> Self {
        Self {
            is_tty,
            prev_lines: 0,
            _cursor: CursorHideGuard::new(is_tty),
        }
    }

    pub fn render_url(&mut self, login_url: &str) -> Result<(), CliError> {
        let code = QrCode::new(login_url.as_bytes())
            .map_err(|e| CliError::General(format!("failed to encode QR login URL: {e}")))?;
        let rendered = code
            .render::<unicode::Dense1x2>()
            .quiet_zone(true)
            .dark_color(unicode::Dense1x2::Dark)
            .light_color(unicode::Dense1x2::Light)
            .build();

        let mut lines: Vec<&str> = rendered.lines().collect();
        if lines.is_empty() {
            lines.push("");
        }

        let mut err = io::stderr().lock();
        if self.is_tty && self.prev_lines > 0 {
            write!(err, "\x1b[{}A\r\x1b[J", self.prev_lines)?;
        }
        writeln!(err, "Scan this QR code with Telegram mobile app:")?;
        for line in &lines {
            writeln!(err, "{line}")?;
        }
        err.flush()?;
        self.prev_lines = lines.len() + 1;
        Ok(())
    }

    pub fn clear(&mut self) {
        if self.is_tty && self.prev_lines > 0 {
            let mut err = io::stderr().lock();
            let _ = write!(err, "\x1b[{}A\r\x1b[J", self.prev_lines);
            let _ = err.flush();
            self.prev_lines = 0;
        }
    }
}

impl Drop for QrTerminalRenderer {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::backspace_erase_cols;

    #[test]
    fn backspace_erase_cols_handles_ascii_cjk_and_zero_width() {
        assert_eq!(backspace_erase_cols('a'), 1);
        assert_eq!(backspace_erase_cols('中'), 2);
        assert_eq!(backspace_erase_cols('語'), 2);
        assert_eq!(backspace_erase_cols('\u{0301}'), 1);
    }
}
