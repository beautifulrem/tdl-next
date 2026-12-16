use std::io::{self, Write};

use qrcode::QrCode;
use qrcode::render::unicode;
use zeroize::Zeroizing;

use super::term_supports_ansi_cursor;
use crate::exit_code::CliError;
use crate::term::CursorHideGuard;

/// Renders QR login tokens smoothly in place on `stderr` without entering alternate screen.
pub(crate) struct QrTerminalRenderer {
    is_tty: bool,
    color: bool,
    prev_lines: usize,
    last_url: Option<Zeroizing<String>>,
    cursor: Option<CursorHideGuard>,
}

impl std::fmt::Debug for QrTerminalRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QrTerminalRenderer")
            .field("is_tty", &self.is_tty)
            .field("color", &self.color)
            .field("prev_lines", &self.prev_lines)
            .field("last_url", &self.last_url.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl QrTerminalRenderer {
    pub(crate) fn new(is_tty: bool) -> Self {
        let vt_tty = is_tty && term_supports_ansi_cursor();
        Self {
            is_tty: vt_tty,
            color: false,
            prev_lines: 0,
            last_url: None,
            cursor: None,
        }
    }

    /// Enables black-on-white ANSI styling for scannable contrast on dark terminals.
    pub(crate) fn with_color(mut self, color: bool) -> Self {
        self.color = color && self.is_tty;
        self
    }

    pub(crate) fn render_url(&mut self, login_url: &str) -> Result<(), CliError> {
        crate::connecting::retire();
        if self.is_tty && self.cursor.is_none() {
            self.cursor = Some(CursorHideGuard::new());
        }
        let mut err = io::stderr().lock();
        self.render_url_to(login_url, &mut err)
    }

    fn render_url_to<W: Write>(&mut self, login_url: &str, out: &mut W) -> Result<(), CliError> {
        if self.last_url.as_deref().map(String::as_str) == Some(login_url) {
            return Ok(());
        }
        let code = QrCode::new(login_url.as_bytes())
            .map_err(|e| CliError::General(format!("failed to encode QR login URL: {e}")))?;
        let rendered = code
            .render::<unicode::Dense1x2>()
            .quiet_zone(true)
            .dark_color(unicode::Dense1x2::Dark)
            .light_color(unicode::Dense1x2::Light)
            .build();

        if self.is_tty && self.prev_lines > 0 {
            write!(
                out,
                "{}\x1b[J",
                crate::output::cursor_up_after_lines(self.prev_lines)
            )?;
        }
        writeln!(out, "Scan this QR code with Telegram mobile app:")?;
        let mut rows = 1;
        for line in rendered.lines() {
            rows += 1;
            if self.color {
                writeln!(out, "\x1b[30;47m{line}\x1b[0m")?;
            } else {
                writeln!(out, "{line}")?;
            }
        }
        out.flush()?;
        self.prev_lines = rows;
        self.last_url = Some(Zeroizing::new(login_url.to_string()));
        Ok(())
    }

    pub(crate) fn clear(&mut self) {
        if self.is_tty && self.prev_lines > 0 {
            let mut err = io::stderr().lock();
            let _ = write!(
                err,
                "{}\x1b[J",
                crate::output::cursor_up_after_lines(self.prev_lines)
            );
            let _ = err.flush();
            self.prev_lines = 0;
        }
        self.last_url = None;
    }
}

impl Drop for QrTerminalRenderer {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::QrTerminalRenderer;

    #[test]
    fn qr_renderer_deduplicates_unchanged_token_urls() {
        let mut qr = QrTerminalRenderer::new(false);
        let mut out = Vec::new();
        qr.render_url_to("tg://login?token=abc", &mut out)
            .expect("first render");
        let first_len = out.len();
        assert!(first_len > 0);

        // Polling the same token URL must not reprint the QR block.
        qr.render_url_to("tg://login?token=abc", &mut out)
            .expect("duplicate render");
        assert_eq!(out.len(), first_len);

        // A refreshed token URL renders again.
        qr.render_url_to("tg://login?token=def", &mut out)
            .expect("refreshed render");
        assert!(out.len() > first_len);

        // Clearing resets deduplication state.
        let before_clear = out.len();
        qr.clear();
        qr.render_url_to("tg://login?token=def", &mut out)
            .expect("render after clear");
        assert!(out.len() > before_clear);

        let dbg = format!("{qr:?}");
        assert!(!dbg.contains("tg://login?token=def"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn qr_renderer_redraw_starts_at_first_row() {
        let mut qr = QrTerminalRenderer {
            is_tty: true,
            color: false,
            prev_lines: 0,
            last_url: None,
            cursor: None,
        };
        let mut out = Vec::new();
        qr.render_url_to("tg://login?token=abc", &mut out)
            .expect("first render");
        let first_len = out.len();
        let lines = out.iter().filter(|&&b| b == b'\n').count();
        qr.render_url_to("tg://login?token=def", &mut out)
            .expect("second render");
        let prefix = format!("\x1b[{lines}A\r\x1b[J");
        assert!(
            String::from_utf8_lossy(&out[first_len..]).starts_with(&prefix),
            "second frame must start at the first QR row: {prefix:?}"
        );
        qr.prev_lines = 0;
    }
}
