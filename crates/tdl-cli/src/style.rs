//! ANSI styling for CLI output, matching the TUI theme: named colors, `DIM` for secondary
//! text, no backgrounds, and the brand gradient in 24-bit color when `COLORTERM` allows it.

use tdl_core::brand::{self, Named};

use crate::output::OutputConfig;

/// What a piece of text means; [`Paint`] turns it into an SGR sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ink {
    Dim,
    Bold,
    Accent,
    /// Bold accent, for keys, counts, and names the eye should land on.
    Key,
    Ok,
    Warn,
    Err,
    /// Brand gradient position, `0` Telegram blue to `255` Rust orange.
    Grad(u8),
    /// Progress fill: the gradient at this position on truecolor, plain accent otherwise,
    /// as the TUI draws its bars.
    Fill(u8),
    /// A bold [`Ink::Fill`], for the light band that sweeps across a running bar.
    Glint(u8),
}

impl Ink {
    /// Gradient ink for `t` in `0..=1`.
    pub(crate) fn grad(t: f32) -> Self {
        Self::Grad(Self::byte(t))
    }

    /// Fill ink for cell `i` of a `width`-cell bar.
    pub(crate) fn fill(i: usize, width: usize) -> Self {
        Self::Fill(Self::byte(i as f32 / width.saturating_sub(1).max(1) as f32))
    }

    fn byte(t: f32) -> u8 {
        (t.clamp(0.0, 1.0) * 255.0).round() as u8
    }
}

/// Styles text for one stream; with `color` off every method returns the text unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Paint {
    pub color: bool,
    pub truecolor: bool,
}

impl Paint {
    pub(crate) fn new(color: bool) -> Self {
        let color = color && vt_supported();
        Self {
            color,
            truecolor: color && brand::truecolor(std::env::var("COLORTERM").ok().as_deref()),
        }
    }

    pub(crate) fn stdout(output: &OutputConfig) -> Self {
        Self::new(output.color_stdout())
    }

    pub(crate) fn stderr(output: &OutputConfig) -> Self {
        Self::new(output.color_stderr())
    }

    /// The SGR sequence that starts `ink`, or `None` without color.
    pub(crate) fn sgr(&self, ink: Ink) -> Option<String> {
        if !self.color {
            return None;
        }
        Some(match ink {
            Ink::Dim => "\x1b[2m".into(),
            Ink::Bold => "\x1b[1m".into(),
            Ink::Accent => "\x1b[36m".into(),
            Ink::Key => "\x1b[1;36m".into(),
            Ink::Ok => "\x1b[32m".into(),
            Ink::Warn => "\x1b[33m".into(),
            Ink::Err => "\x1b[1;31m".into(),
            Ink::Glint(t) => format!("\x1b[1m{}", self.sgr(Ink::Fill(t)).unwrap_or_default()),
            Ink::Fill(_) if !self.truecolor => "\x1b[36m".into(),
            Ink::Grad(t) | Ink::Fill(t) => {
                let t = f32::from(t) / 255.0;
                if self.truecolor {
                    let (r, g, b) = brand::gradient(t);
                    format!("\x1b[38;2;{r};{g};{b}m")
                } else {
                    let code = match brand::gradient_named(t) {
                        Named::Cyan => 36,
                        Named::Blue => 34,
                        Named::Magenta => 35,
                        Named::Red => 31,
                    };
                    format!("\x1b[{code}m")
                }
            }
        })
    }

    /// `text` in `ink`, reset afterwards.
    pub(crate) fn ink(&self, text: &str, ink: Ink) -> String {
        match self.sgr(ink) {
            Some(sgr) if !text.is_empty() => format!("{sgr}{text}\x1b[0m"),
            _ => text.to_string(),
        }
    }

    /// `text` with the brand gradient running across its characters; for the wordmark only,
    /// since per-character colors split words for anything that searches the output.
    pub(crate) fn word(&self, text: &str) -> String {
        if !self.color {
            return text.to_string();
        }
        let n = text.chars().count().saturating_sub(1).max(1) as f32;
        let mut out = String::new();
        for (i, ch) in text.chars().enumerate() {
            if let Some(sgr) = self.sgr(Ink::grad(i as f32 / n)) {
                out.push_str(&sgr);
            }
            out.push(ch);
        }
        out.push_str("\x1b[0m");
        out
    }
}

/// How a command ended, shown as the glyph in front of its receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Ok,
    Partial,
}

impl Paint {
    /// One result line: a status glyph on color terminals, a bold headline, and dim
    /// details joined with ` · `; empty details are dropped. Plain:
    /// `Downloaded 4 files · 2 already downloaded`.
    pub(crate) fn receipt(&self, outcome: Outcome, headline: &str, details: &[String]) -> String {
        let mut out = String::new();
        if self.color {
            let (glyph, ink) = match outcome {
                Outcome::Ok => ("✓", Ink::Ok),
                Outcome::Partial => ("!", Ink::Warn),
            };
            out.push_str(&self.ink(glyph, ink));
            out.push(' ');
        }
        out.push_str(&self.ink(headline, Ink::Bold));
        for detail in details.iter().filter(|d| !d.is_empty()) {
            out.push_str(&self.ink(&format!(" · {detail}"), Ink::Dim));
        }
        out
    }

    /// `Key: value` lines as a block of right-aligned dim keys; other lines, and keys too
    /// long to align, pass through. A trailing newline is kept.
    pub(crate) fn fields(&self, text: &str) -> String {
        const KEY_MAX: usize = 14;
        if !self.color {
            return text.to_string();
        }
        let len = |k: &str| k.chars().count();
        let key_width = text
            .lines()
            .filter_map(|l| l.split_once(": ").map(|(k, _)| len(k)))
            .filter(|&n| n <= KEY_MAX)
            .max()
            .unwrap_or(0);
        let mut out = text
            .lines()
            .map(|line| match line.split_once(": ") {
                Some((key, value)) if len(key) <= KEY_MAX => {
                    let pad = " ".repeat(key_width.saturating_sub(len(key)));
                    format!("{pad}{}  {value}", self.ink(key, Ink::Dim))
                }
                _ => line.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n");
        if text.ends_with('\n') {
            out.push('\n');
        }
        out
    }
}

/// `n noun`, adding `s` unless `n` is one.
pub(crate) fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// `text` when `n` is non-zero, for optional receipt details.
pub(crate) fn nonzero(n: usize, text: impl FnOnce(usize) -> String) -> String {
    if n == 0 { String::new() } else { text(n) }
}

/// Whether the console understands ANSI escapes; always true outside Windows.
pub(crate) fn vt_supported() -> bool {
    #[cfg(windows)]
    {
        crossterm::ansi_support::supports_ansi()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_paint_returns_text_unchanged() {
        let p = Paint::new(false);
        assert_eq!(p.ink("error:", Ink::Err), "error:");
        assert_eq!(p.word("TDL-NEXT"), "TDL-NEXT");
    }

    #[test]
    fn receipts_read_plainly_without_color() {
        let p = Paint::new(false);
        let line = p.receipt(
            Outcome::Ok,
            &format!("Downloaded {}", count(1, "file")),
            &[nonzero(0, |n| format!("{n} skipped")), "2.0 MiB".into()],
        );
        assert_eq!(line, "Downloaded 1 file · 2.0 MiB");
        assert_eq!(p.fields("Status: OK"), "Status: OK");
        let color = Paint {
            color: true,
            truecolor: false,
        };
        let block = color.fields("Version: 1\nOS/Arch: x\n");
        assert!(block.ends_with('\n'), "keeps the final newline: {block:?}");
        assert!(block.starts_with("\x1b[2mVersion"));
    }

    #[test]
    fn named_colors_without_truecolor_and_rgb_with_it() {
        let named = Paint {
            color: true,
            truecolor: false,
        };
        assert_eq!(named.ink("x", Ink::Grad(0)), "\x1b[36mx\x1b[0m");
        assert_eq!(named.ink("x", Ink::Grad(255)), "\x1b[31mx\x1b[0m");
        let rgb = Paint {
            color: true,
            truecolor: true,
        };
        assert_eq!(rgb.ink("x", Ink::Grad(0)), "\x1b[38;2;42;171;238mx\x1b[0m");
        assert_eq!(rgb.ink("x", Ink::Fill(0)), "\x1b[38;2;42;171;238mx\x1b[0m");
        assert_eq!(named.ink("x", Ink::Fill(255)), "\x1b[36mx\x1b[0m");
    }
}
