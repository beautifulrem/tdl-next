use std::path::PathBuf;
use std::time::Duration;

use tdl_core::{AppProfile, Namespace};
use tdl_engine::UpdateNotifier;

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

/// Color mode for the TUI.
///
/// Color mode only uses the terminal's named ANSI colors and never paints a
/// background, so the UI follows the user's own dark or light theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TuiColorMode {
    /// `Mono` when `NO_COLOR` is set, `Color` otherwise.
    #[default]
    Auto,
    /// Named ANSI colors plus bold/dim/reverse.
    Color,
    /// No SGR color codes at all (`NO_COLOR`); bold/dim/reverse carry the hierarchy.
    Mono,
}

impl TuiColorMode {
    /// Detects the effective color mode using an environment lookup closure.
    pub fn detect_from_env<F>(get_env: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        if tdl_core::brand::no_color(get_env("NO_COLOR").as_deref()) {
            Self::Mono
        } else {
            Self::Color
        }
    }

    /// Resolves `Auto` from the current process environment.
    pub fn resolve(self) -> Self {
        match self {
            Self::Auto => Self::detect_from_env(|key| std::env::var(key).ok()),
            concrete => concrete,
        }
    }

    /// Toggles between `Color` and `Mono`.
    pub const fn toggle(self) -> Self {
        match self {
            Self::Mono => Self::Color,
            Self::Auto | Self::Color => Self::Mono,
        }
    }

    /// Human-readable label for Settings/Status display.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Color => "color",
            Self::Mono => "mono",
        }
    }
}

/// Configuration for [`crate::run_tui_with_backend`] and [`crate::TuiApp`].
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
    /// Startup banner and transitions; off for reduced motion.
    pub animations: bool,
    /// Base Telegram API profile preserved across namespace switches; when `None`, falls
    /// back to the startup engine's profile.
    pub app_profile: Option<AppProfile>,
    /// Checks for a newer stable release in the background and offers it; `None` never
    /// checks.
    pub update_notifier: Option<UpdateNotifier>,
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
            download_dir: PathBuf::from("downloads"),
            mouse_enabled: true,
            animations: true,
            app_profile: None,
            update_notifier: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TuiColorMode;

    #[test]
    fn detect_from_env_only_drops_color_for_non_empty_no_color() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == k)
                    .map(|(_, v)| (*v).to_string())
            }
        };
        assert_eq!(
            TuiColorMode::detect_from_env(env(&[("TERM", "vt100")])),
            TuiColorMode::Color
        );
        assert_eq!(
            TuiColorMode::detect_from_env(env(&[("NO_COLOR", "")])),
            TuiColorMode::Color
        );
        assert_eq!(
            TuiColorMode::detect_from_env(env(&[("NO_COLOR", "1"), ("COLORTERM", "truecolor")])),
            TuiColorMode::Mono
        );
    }
}
