use std::path::PathBuf;
use std::time::Duration;

use tdl_core::Namespace;

/// The 6 top-level fullscreen TUI views (`1`–`6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TuiView {
    #[default]
    Transfers,
    Queue,
    History,
    Chats,
    Network,
    Accounts,
}

impl TuiView {
    /// Ordered slice of all 6 views.
    pub const ALL: [Self; 6] = [
        Self::Transfers,
        Self::Queue,
        Self::History,
        Self::Chats,
        Self::Network,
        Self::Accounts,
    ];

    /// 0-based index of this view (`0..6`).
    pub const fn index(self) -> usize {
        match self {
            Self::Transfers => 0,
            Self::Queue => 1,
            Self::History => 2,
            Self::Chats => 3,
            Self::Network => 4,
            Self::Accounts => 5,
        }
    }

    /// 1-based tab number (`1..=6`).
    pub const fn number(self) -> usize {
        self.index() + 1
    }

    /// Looks up a view by 0-based index (`0..6`).
    pub const fn from_index(idx: usize) -> Option<Self> {
        match idx {
            0 => Some(Self::Transfers),
            1 => Some(Self::Queue),
            2 => Some(Self::History),
            3 => Some(Self::Chats),
            4 => Some(Self::Network),
            5 => Some(Self::Accounts),
            _ => None,
        }
    }

    /// Canonical English view title matching E2E header assertions.
    pub const fn title(self) -> &'static str {
        match self {
            Self::Transfers => "Transfers",
            Self::Queue => "Queue",
            Self::History => "History",
            Self::Chats => "Chats",
            Self::Network => "Network",
            Self::Accounts => "Accounts",
        }
    }

    /// Cycles forward to the next view (`Accounts` -> `Transfers`).
    pub const fn next(self) -> Self {
        let idx = (self.index() + 1) % Self::ALL.len();
        Self::ALL[idx]
    }

    /// Cycles backward to the previous view (`Transfers` -> `Accounts`).
    pub const fn prev(self) -> Self {
        let idx = (self.index() + Self::ALL.len() - 1) % Self::ALL.len();
        Self::ALL[idx]
    }
}

/// Terminal color capability mode for the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TuiColorMode {
    /// Detect from `NO_COLOR`, `TERM`, and `COLORTERM`.
    #[default]
    Auto,
    /// Monochrome (`NO_COLOR`): zero SGR foreground/background color codes.
    Mono,
    /// Basic 16 named ANSI colors (safe for `vt100`/`dumb`/empty `COLORTERM`).
    Ansi16,
    /// 256-color indexed palette.
    Ansi256,
    /// 24-bit RGB palette.
    TrueColor,
}

impl TuiColorMode {
    /// Detects the effective color mode using an environment lookup closure.
    pub fn detect_from_env<F>(get_env: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        if get_env("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            return Self::Mono;
        }
        let term = get_env("TERM").unwrap_or_default();
        let term_lower = term.trim().to_ascii_lowercase();
        if matches!(term_lower.as_str(), "vt100" | "dumb" | "linux" | "ansi") {
            return Self::Ansi16;
        }
        let colorterm = get_env("COLORTERM").unwrap_or_default();
        let ct_lower = colorterm.trim().to_ascii_lowercase();
        if ct_lower.contains("truecolor") || ct_lower.contains("24bit") {
            return Self::TrueColor;
        }
        if term_lower.contains("256color") {
            return Self::Ansi256;
        }
        Self::Ansi16
    }

    /// Resolves `Auto` from the current process environment.
    pub fn resolve(self) -> Self {
        match self {
            Self::Auto => Self::detect_from_env(|key| std::env::var(key).ok()),
            concrete => concrete,
        }
    }

    /// Cycles manually through concrete color modes (`TrueColor -> Ansi256 -> Ansi16 -> Mono`).
    pub const fn cycle(self) -> Self {
        match self.resolve_const() {
            Self::TrueColor => Self::Ansi256,
            Self::Ansi256 => Self::Ansi16,
            Self::Ansi16 => Self::Mono,
            Self::Mono | Self::Auto => Self::TrueColor,
        }
    }

    const fn resolve_const(self) -> Self {
        match self {
            Self::Auto => Self::Ansi16,
            other => other,
        }
    }

    /// Human-readable label for Settings/Status display.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Mono => "mono",
            Self::Ansi16 => "ansi16",
            Self::Ansi256 => "ansi256",
            Self::TrueColor => "truecolor",
        }
    }
}

/// Configuration for [`crate::run_tui`] and [`crate::TuiApp`].
#[derive(Debug, Clone)]
pub struct TuiConfig {
    pub namespace: Namespace,
    pub initial_view: TuiView,
    pub color_mode: TuiColorMode,
    pub tick_rate: Duration,
    pub metrics_poll_rate: Duration,
    pub history_limit: usize,
    pub download_dir: PathBuf,
    pub mouse_enabled: bool,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            namespace: Namespace::default(),
            initial_view: TuiView::Transfers,
            color_mode: TuiColorMode::Auto,
            tick_rate: Duration::from_millis(100),
            metrics_poll_rate: Duration::from_millis(1000),
            history_limit: 200,
            download_dir: PathBuf::from("."),
            mouse_enabled: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TuiColorMode;

    #[test]
    fn detect_from_env_checks_256color_before_empty_colorterm() {
        let mode = TuiColorMode::detect_from_env(|k| match k {
            "TERM" => Some("xterm-256color".to_string()),
            _ => None,
        });
        assert_eq!(mode, TuiColorMode::Ansi256);

        let mode_empty_ct = TuiColorMode::detect_from_env(|k| match k {
            "TERM" => Some("xterm-256color".to_string()),
            "COLORTERM" => Some(String::new()),
            _ => None,
        });
        assert_eq!(mode_empty_ct, TuiColorMode::Ansi256);

        let mode_truecolor = TuiColorMode::detect_from_env(|k| match k {
            "TERM" => Some("xterm-256color".to_string()),
            "COLORTERM" => Some("truecolor".to_string()),
            _ => None,
        });
        assert_eq!(mode_truecolor, TuiColorMode::TrueColor);

        let mode_vt100 = TuiColorMode::detect_from_env(|k| match k {
            "TERM" => Some("vt100".to_string()),
            "COLORTERM" => Some("truecolor".to_string()),
            _ => None,
        });
        assert_eq!(mode_vt100, TuiColorMode::Ansi16);

        let mode_no_color = TuiColorMode::detect_from_env(|k| match k {
            "NO_COLOR" => Some("1".to_string()),
            "TERM" => Some("xterm-256color".to_string()),
            "COLORTERM" => Some("truecolor".to_string()),
            _ => None,
        });
        assert_eq!(mode_no_color, TuiColorMode::Mono);
    }
}
