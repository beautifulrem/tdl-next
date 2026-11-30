//! ANSI styling for CLI output, matching the TUI theme: named colors, `DIM` for secondary
//! text, no backgrounds, and the brand gradient in 24-bit color when `COLORTERM` allows it.

use tdl_core::brand::{self, Named};

use crate::output::OutputConfig;

/// What a piece of text means; [`Paint`] turns it into an SGR sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ink {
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
}

impl Ink {
    /// Gradient ink for `t` in `0..=1`.
    pub fn grad(t: f32) -> Self {
        Self::Grad(Self::byte(t))
    }

    /// Fill ink for cell `i` of a `width`-cell bar.
    pub fn fill(i: usize, width: usize) -> Self {
        Self::Fill(Self::byte(i as f32 / width.saturating_sub(1).max(1) as f32))
    }

    fn byte(t: f32) -> u8 {
        (t.clamp(0.0, 1.0) * 255.0).round() as u8
    }
}

/// Styles text for one stream; with `color` off every method returns the text unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Paint {
    pub color: bool,
    pub truecolor: bool,
}

impl Paint {
    pub const PLAIN: Self = Self {
        color: false,
        truecolor: false,
    };

    pub fn new(color: bool) -> Self {
        let color = color && vt_supported();
        Self {
            color,
            truecolor: color && brand::truecolor(std::env::var("COLORTERM").ok().as_deref()),
        }
    }

    pub fn stdout(output: &OutputConfig) -> Self {
        Self::new(output.color_stdout())
    }

    pub fn stderr(output: &OutputConfig) -> Self {
        Self::new(output.color_stderr())
    }

    /// The SGR sequence that starts `ink`, or `None` without color.
    pub fn sgr(&self, ink: Ink) -> Option<String> {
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
    pub fn ink(&self, text: &str, ink: Ink) -> String {
        match self.sgr(ink) {
            Some(sgr) if !text.is_empty() => format!("{sgr}{text}\x1b[0m"),
            _ => text.to_string(),
        }
    }

    /// `text` with the brand gradient running across its characters; for the wordmark only,
    /// since per-character colors split words for anything that searches the output.
    pub fn word(&self, text: &str) -> String {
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

    /// A `width`-cell progress bar like the TUI's: gradient fill on truecolor, accent
    /// otherwise, and a dim track.
    pub fn bar(&self, ratio: f64, width: usize) -> String {
        let (full, half, rest) = brand::bar_cells(ratio, width);
        let filled: Vec<&str> = (0..full)
            .map(|_| brand::BAR_FULL)
            .chain(half.then_some(brand::BAR_HALF))
            .collect();
        let mut out = String::new();
        if self.truecolor {
            for (i, g) in filled.iter().enumerate() {
                out.push_str(&self.ink(g, Ink::fill(i, width)));
            }
        } else {
            out.push_str(&self.ink(&filled.concat(), Ink::Accent));
        }
        out.push_str(&self.ink(&brand::BAR_EMPTY.repeat(rest), Ink::Dim));
        out
    }
}

/// Whether the console understands ANSI escapes; always true outside Windows.
pub fn vt_supported() -> bool {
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
        let p = Paint::PLAIN;
        assert_eq!(p.ink("error:", Ink::Err), "error:");
        assert_eq!(p.word("TDL-NEXT"), "TDL-NEXT");
        assert_eq!(p.bar(0.5, 4), "━━──");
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
        assert!(!rgb.bar(1.0, 6).contains("\x1b[4"), "no backgrounds");
    }
}
