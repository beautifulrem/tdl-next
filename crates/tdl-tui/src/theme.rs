use ratatui::style::{Color, Modifier, Style};

use crate::config::TuiColorMode;

/// Semantic styles shared by every TUI widget.
///
/// Color mode uses only named ANSI colors on the terminal's own background, so
/// the same theme reads on dark and light terminal palettes. Secondary text is
/// `DIM` rather than a gray, because ANSI gray/bright-black collide with some
/// themes' backgrounds (Solarized). Under [`TuiColorMode::Mono`] every style
/// keeps `fg`/`bg` unset and relies on bold/dim/reverse alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiTheme {
    pub color_mode: TuiColorMode,
    pub base: Style,
    /// Brand/focus color: focused borders, keys, progress fill.
    pub accent: Style,
    /// Secondary text, column headers, unfocused borders.
    pub muted: Style,
    pub title: Style,
    pub active_tab: Style,
    pub selection: Style,
    pub key: Style,
    pub ok: Style,
    pub warn: Style,
    pub err: Style,
}

impl TuiTheme {
    /// Builds a theme from a concrete or `Auto` [`TuiColorMode`].
    pub fn from_mode(mode: TuiColorMode) -> Self {
        let mode = mode.resolve();
        let color = mode != TuiColorMode::Mono;
        let fg = |c: Color| {
            if color {
                Style::new().fg(c)
            } else {
                Style::new()
            }
        };
        Self {
            color_mode: mode,
            base: Style::new(),
            accent: fg(Color::Cyan),
            muted: Style::new().add_modifier(Modifier::DIM),
            title: Style::new().add_modifier(Modifier::BOLD),
            active_tab: fg(Color::Cyan).add_modifier(Modifier::REVERSED | Modifier::BOLD),
            // Reset clears per-span colors so the reversed row reads as one bar.
            selection: if color {
                Style::new().fg(Color::Reset)
            } else {
                Style::new()
            }
            .add_modifier(Modifier::REVERSED | Modifier::BOLD)
            .remove_modifier(Modifier::DIM),
            key: fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ok: fg(Color::Green),
            warn: fg(Color::Yellow),
            err: fg(Color::Red).add_modifier(Modifier::BOLD),
        }
    }

    /// Detects the theme using an environment lookup closure (`NO_COLOR`).
    pub fn detect_from_env<F>(get_env: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::from_mode(TuiColorMode::detect_from_env(get_env))
    }

    /// Switches between color and mono.
    pub fn toggled(&self) -> Self {
        Self::from_mode(self.color_mode.toggle())
    }
}
