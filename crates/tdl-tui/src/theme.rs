use ratatui::style::{Color, Modifier, Style};

use tdl_core::brand::{self, Named};

use crate::config::TuiColorMode;

/// How brand gradients render: not at all in mono, as named colors, or as 24-bit color
/// when the terminal advertises it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gradient {
    Off,
    Named,
    Rgb,
}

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
    pub(crate) gradient: Gradient,
    /// Whether the terminal advertises 24-bit color; kept across color toggles.
    truecolor: bool,
    /// Whether the terminal background is light, so faded borders blend toward white.
    light: bool,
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
            // Reset and un-dim so a title on an edge shared with another panel keeps its
            // own look instead of that panel's border style.
            title: if color {
                Style::new().fg(Color::Reset)
            } else {
                Style::new()
            }
            .add_modifier(Modifier::BOLD)
            .remove_modifier(Modifier::DIM),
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
            gradient: if color {
                Gradient::Named
            } else {
                Gradient::Off
            },
            truecolor: false,
            light: false,
        }
    }

    /// Records a light terminal background, as `COLORFGBG` reports it (`fg;bg` with the
    /// background as an ANSI index, `7` or `15` for white). Dark is assumed otherwise.
    #[must_use]
    pub(crate) fn with_background(mut self, colorfgbg: Option<&str>) -> Self {
        self.light = colorfgbg
            .and_then(|v| v.rsplit(';').next())
            .is_some_and(|bg| matches!(bg.trim(), "7" | "15"));
        self
    }

    /// The color a faded border blends toward: the terminal's black or white.
    pub(crate) fn backdrop(&self) -> (u8, u8, u8) {
        if self.light {
            (255, 255, 255)
        } else {
            (0, 0, 0)
        }
    }

    /// Upgrades the gradient to 24-bit color when `truecolor` and colors are on.
    #[must_use]
    pub fn with_truecolor(mut self, truecolor: bool) -> Self {
        self.truecolor = truecolor;
        if truecolor && self.gradient == Gradient::Named {
            self.gradient = Gradient::Rgb;
        }
        self
    }

    /// [`Self::ink`] brightened toward white by `strength` in `0..=1`, for light sweeps.
    pub(crate) fn shine(&self, t: f32, strength: f32) -> Style {
        let s = strength.clamp(0.0, 1.0);
        match self.gradient {
            Gradient::Off => Style::new().add_modifier(Modifier::BOLD),
            Gradient::Rgb => {
                let (r, g, b) = brand::gradient(t);
                let far = if self.light { 0.0 } else { 255.0 };
                let lift = |c: u8| (f32::from(c) + (far - f32::from(c)) * s * 0.7) as u8;
                Style::new().fg(Color::Rgb(lift(r), lift(g), lift(b)))
            }
            Gradient::Named => Style::new().fg(match brand::gradient_named(t) {
                Named::Cyan => Color::LightCyan,
                Named::Blue => Color::LightBlue,
                Named::Magenta => Color::LightMagenta,
                Named::Red => Color::LightRed,
            }),
        }
    }

    /// [`Self::ink`] at brightness `k`: below `1` it fades toward the backdrop, above `1`
    /// it lifts away from it. Without 24-bit color the fade is `DIM` and the lift `BOLD`.
    pub(crate) fn glow(&self, t: f32, k: f32) -> Style {
        if self.gradient == Gradient::Rgb {
            let (from, to, a) = if k <= 1.0 {
                (self.backdrop(), brand::gradient(t), k.max(0.0))
            } else {
                let far = if self.light { 0 } else { 255 };
                (brand::gradient(t), (far, far, far), (k - 1.0).min(1.0))
            };
            let mix = |a0: u8, b0: u8| (f32::from(a0) + (f32::from(b0) - f32::from(a0)) * a) as u8;
            return Style::new().fg(Color::Rgb(
                mix(from.0, to.0),
                mix(from.1, to.1),
                mix(from.2, to.2),
            ));
        }
        let ink = self.ink(t);
        if k < 0.5 {
            ink.add_modifier(Modifier::DIM)
        } else if k > 1.0 {
            ink.add_modifier(Modifier::BOLD)
        } else {
            ink
        }
    }

    /// Foreground style at `t` along the Telegram-blue-to-Rust-orange gradient.
    pub(crate) fn ink(&self, t: f32) -> Style {
        match self.gradient {
            Gradient::Off => Style::new(),
            Gradient::Rgb => {
                let (r, g, b) = brand::gradient(t);
                Style::new().fg(Color::Rgb(r, g, b))
            }
            Gradient::Named => Style::new().fg(match brand::gradient_named(t) {
                Named::Cyan => Color::Cyan,
                Named::Blue => Color::Blue,
                Named::Magenta => Color::Magenta,
                Named::Red => Color::Red,
            }),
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
    pub(crate) fn toggled(&self) -> Self {
        Self {
            light: self.light,
            ..Self::from_mode(self.color_mode.toggle()).with_truecolor(self.truecolor)
        }
    }
}
