use ratatui::style::{Color, Modifier, Style};

use crate::config::TuiColorMode;

/// Resolved palette & modifier theme for all TUI widgets.
///
/// Under [`TuiColorMode::Mono`] (`NO_COLOR`), every [`Style`] has `fg == None` and
/// `bg == None` so Ratatui emits zero SGR color codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiTheme {
    pub color_mode: TuiColorMode,
    pub base: Style,
    pub header: Style,
    pub active_tab: Style,
    pub inactive_tab: Style,
    pub border: Style,
    pub focused_border: Style,
    pub selection: Style,
    pub gauge: Style,
    pub gauge_bg: Style,
    pub ok: Style,
    pub warn: Style,
    pub err: Style,
    pub muted: Style,
    pub title: Style,
    pub key_hint: Style,
    pub modal_bg: Style,
}

impl TuiTheme {
    /// Builds a theme from a concrete or `Auto` [`TuiColorMode`].
    pub fn from_mode(mode: TuiColorMode) -> Self {
        match mode.resolve() {
            TuiColorMode::Mono => Self::monochrome(),
            TuiColorMode::Ansi16 => Self::ansi16(),
            TuiColorMode::Ansi256 => Self::ansi256(),
            TuiColorMode::TrueColor | TuiColorMode::Auto => Self::truecolor(),
        }
    }

    /// Detects the theme using an environment lookup closure (`NO_COLOR`, `TERM`, `COLORTERM`).
    pub fn detect_from_env<F>(get_env: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::from_mode(TuiColorMode::detect_from_env(get_env))
    }

    /// Strict monochrome theme (`NO_COLOR=1`): zero `.fg(...)`/`.bg(...)` colors.
    pub fn monochrome() -> Self {
        let base = Style::default();
        Self {
            color_mode: TuiColorMode::Mono,
            base,
            header: base.add_modifier(Modifier::BOLD),
            active_tab: base.add_modifier(Modifier::BOLD | Modifier::REVERSED),
            inactive_tab: base.add_modifier(Modifier::DIM),
            border: base,
            focused_border: base.add_modifier(Modifier::BOLD),
            selection: base.add_modifier(Modifier::BOLD | Modifier::REVERSED),
            gauge: base.add_modifier(Modifier::REVERSED),
            gauge_bg: base,
            ok: base.add_modifier(Modifier::BOLD),
            warn: base.add_modifier(Modifier::UNDERLINED),
            err: base.add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            muted: base.add_modifier(Modifier::DIM),
            title: base.add_modifier(Modifier::BOLD),
            key_hint: base.add_modifier(Modifier::BOLD),
            modal_bg: base,
        }
    }

    /// Low-color 16-color ANSI theme (named ANSI colors only; never `Indexed` or `Rgb`).
    pub fn ansi16() -> Self {
        let base = Style::default();
        Self {
            color_mode: TuiColorMode::Ansi16,
            base,
            header: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            active_tab: Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            inactive_tab: Style::default().fg(Color::Gray),
            border: Style::default().fg(Color::DarkGray),
            focused_border: Style::default().fg(Color::Cyan),
            selection: Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD),
            gauge: Style::default().fg(Color::Green),
            gauge_bg: Style::default().fg(Color::DarkGray),
            ok: Style::default().fg(Color::Green),
            warn: Style::default().fg(Color::Yellow),
            err: Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            muted: Style::default().fg(Color::Gray),
            title: Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
            key_hint: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            modal_bg: Style::default(),
        }
    }

    /// 256-color indexed palette theme.
    pub fn ansi256() -> Self {
        let base = Style::default();
        Self {
            color_mode: TuiColorMode::Ansi256,
            base,
            header: Style::default()
                .fg(Color::Indexed(45))
                .add_modifier(Modifier::BOLD),
            active_tab: Style::default()
                .fg(Color::Indexed(16))
                .bg(Color::Indexed(45))
                .add_modifier(Modifier::BOLD),
            inactive_tab: Style::default().fg(Color::Indexed(246)),
            border: Style::default().fg(Color::Indexed(240)),
            focused_border: Style::default().fg(Color::Indexed(45)),
            selection: Style::default()
                .fg(Color::Indexed(231))
                .bg(Color::Indexed(24))
                .add_modifier(Modifier::BOLD),
            gauge: Style::default().fg(Color::Indexed(42)),
            gauge_bg: Style::default().fg(Color::Indexed(236)),
            ok: Style::default().fg(Color::Indexed(42)),
            warn: Style::default().fg(Color::Indexed(214)),
            err: Style::default()
                .fg(Color::Indexed(196))
                .add_modifier(Modifier::BOLD),
            muted: Style::default().fg(Color::Indexed(244)),
            title: Style::default()
                .fg(Color::Indexed(255))
                .add_modifier(Modifier::BOLD),
            key_hint: Style::default()
                .fg(Color::Indexed(221))
                .add_modifier(Modifier::BOLD),
            modal_bg: Style::default().bg(Color::Indexed(234)),
        }
    }

    /// 24-bit TrueColor theme.
    pub fn truecolor() -> Self {
        let base = Style::default();
        Self {
            color_mode: TuiColorMode::TrueColor,
            base,
            header: Style::default()
                .fg(Color::Rgb(86, 182, 194))
                .add_modifier(Modifier::BOLD),
            active_tab: Style::default()
                .fg(Color::Rgb(20, 24, 30))
                .bg(Color::Rgb(86, 182, 194))
                .add_modifier(Modifier::BOLD),
            inactive_tab: Style::default().fg(Color::Rgb(145, 154, 168)),
            border: Style::default().fg(Color::Rgb(68, 76, 92)),
            focused_border: Style::default().fg(Color::Rgb(86, 182, 194)),
            selection: Style::default()
                .fg(Color::Rgb(245, 247, 250))
                .bg(Color::Rgb(42, 74, 102))
                .add_modifier(Modifier::BOLD),
            gauge: Style::default().fg(Color::Rgb(98, 200, 128)),
            gauge_bg: Style::default().fg(Color::Rgb(45, 50, 62)),
            ok: Style::default().fg(Color::Rgb(98, 200, 128)),
            warn: Style::default().fg(Color::Rgb(230, 180, 80)),
            err: Style::default()
                .fg(Color::Rgb(235, 95, 102))
                .add_modifier(Modifier::BOLD),
            muted: Style::default().fg(Color::Rgb(130, 138, 152)),
            title: Style::default()
                .fg(Color::Rgb(230, 234, 242))
                .add_modifier(Modifier::BOLD),
            key_hint: Style::default()
                .fg(Color::Rgb(230, 180, 80))
                .add_modifier(Modifier::BOLD),
            modal_bg: Style::default().bg(Color::Rgb(24, 28, 36)),
        }
    }

    /// Cycles to the next concrete color mode (`TrueColor -> Ansi256 -> Ansi16 -> Mono`).
    pub fn cycle(&self) -> Self {
        Self::from_mode(self.color_mode.cycle())
    }
}
