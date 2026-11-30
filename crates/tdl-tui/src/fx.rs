//! Motion. Every effect is a pure function of elapsed time, so a frame at a given time is
//! reproducible in tests and nothing redraws once the effect ends.

use std::time::Duration;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use tdl_core::brand::{Banner, Ink};

use crate::theme::TuiTheme;

// Splash timeline in milliseconds: decrypt, laser etch, shimmer, color flow, dissolve.
const HATCH_IN: f32 = 280.0;
const DECRYPT_FROM: f32 = 40.0;
const LASER_FROM: f32 = 280.0;
const LASER_TO: f32 = 860.0;
const SPARKS: u32 = 40;
const SPARK_LIFE: f32 = 380.0;
const LABEL_FROM: f32 = 520.0;
const SUBTITLE_FROM: f32 = 700.0;
const SHINE_FROM: f32 = 880.0;
const SHINE_MS: f32 = 320.0;
/// A short burst where word rows jump sideways with inverted hues, like a bad signal.
const GLITCH: (f32, f32) = (1210.0, 1250.0);
const DISSOLVE_FROM: f32 = 1300.0;
const SPLASH_END: f32 = 1600.0;
/// Frame interval while an effect runs.
pub const FRAME: Duration = Duration::from_millis(33);
/// The splash needs this much room; smaller terminals start straight in the UI.
pub const SPLASH_MIN: (u16, u16) = (60, 14);

const SCRAMBLE_GLYPHS: [char; 12] = ['▖', '▗', '▘', '▝', '▚', '▞', '▙', '▛', '▜', '▟', '▓', '▒'];

/// Running effects and their clock.
#[derive(Debug, Default)]
pub struct Fx {
    now: Duration,
    splash: Option<Duration>,
    banner_text: (String, String, String),
}

impl Fx {
    /// Advances the effect clock and retires finished effects.
    pub fn advance(&mut self, dt: Duration) {
        self.now += dt;
        if self
            .splash
            .is_some_and(|start| ms(self.now - start) >= SPLASH_END)
        {
            self.splash = None;
        }
    }

    /// Starts the startup banner with its label, version and subtitle.
    pub fn start_splash(&mut self, label: &str, version: &str, subtitle: &str) {
        self.splash = Some(self.now);
        self.banner_text = (label.into(), version.into(), subtitle.into());
    }

    /// Ends the splash at once; returns whether one was showing.
    pub fn skip_splash(&mut self) -> bool {
        self.splash.take().is_some()
    }

    /// Whether an effect needs frames at [`FRAME`] pace.
    pub fn is_live(&self) -> bool {
        self.splash.is_some()
    }

    /// Paints running effects over the finished UI frame.
    pub fn render(&self, buf: &mut Buffer, theme: &TuiTheme) {
        if let Some(start) = self.splash {
            let (label, version, subtitle) = &self.banner_text;
            splash(buf, theme, ms(self.now - start), label, version, subtitle);
        }
    }
}

fn ms(d: Duration) -> f32 {
    d.as_secs_f32() * 1000.0
}

/// Stable per-cell noise in `0..1`.
fn noise(x: u16, y: u16, salt: u32) -> f32 {
    let mut h =
        u32::from(x).wrapping_mul(0x9E37_79B9) ^ u32::from(y).wrapping_mul(0x85EB_CA6B) ^ salt;
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297A_2D39);
    h ^= h >> 15;
    (h >> 8) as f32 / (1u32 << 24) as f32
}

fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

fn ease_in_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn put(buf: &mut Buffer, x: u16, y: u16, ch: char, style: Style) {
    if buf.area.contains((x, y).into()) {
        buf[(x, y)]
            .set_char(ch)
            .set_style(Style::reset().patch(style));
    }
}

/// The startup banner. Hatching sweeps in while the word sits encrypted as dim noise; a
/// laser crosses it left to right, forging each column white-hot and throwing sparks that
/// fall under gravity; a light band shimmers over the finished word while the gradient
/// flows into place; then the whole screen dissolves into the UI.
fn splash(buf: &mut Buffer, theme: &TuiTheme, t: f32, label: &str, version: &str, subtitle: &str) {
    let area = buf.area;
    let width = area.width.saturating_sub(4).min(100);
    let Some(banner) = Banner::new(width, label, version, subtitle) else {
        return;
    };
    let ox = area.x + (area.width - banner.width) / 2;
    let oy = area.y + area.height.saturating_sub(banner.height + 2) / 2;
    let dissolve = ((t - DISSOLVE_FROM) / (SPLASH_END - DISSOLVE_FROM)).clamp(0.0, 1.0);
    let frame = (t / 40.0) as u32;
    let gone = |x: u16, y: u16| noise(x, y, 7) < dissolve;

    // A blank backdrop that the dissolve eats cell by cell.
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if !gone(x, y) {
                buf[(x, y)].reset();
            }
        }
    }

    let (w0, w1) = banner.word;
    let word_w = f32::from(w1 - w0).max(1.0);
    // Laser head, in columns from the word's left edge.
    let laser = ease_in_out((t - LASER_FROM) / (LASER_TO - LASER_FROM)) * (word_w + 2.0) - 1.0;
    let lasing = (LASER_FROM..LASER_TO).contains(&t);
    // Color flow: the gradient slides into place as the word cools.
    let flow = (1.0 - ((t - LASER_FROM) / (DISSOLVE_FROM - LASER_FROM)).clamp(0.0, 1.0)) * 0.45;
    let glitch = (GLITCH.0..GLITCH.1).contains(&t);

    for cell in &banner.cells {
        let (x, y) = (ox + cell.x, oy + cell.y);
        if gone(x, y) {
            continue;
        }
        // Letters span the whole gradient; the hatching runs it across the banner.
        let base = if cell.ink == Ink::Hatch {
            banner.hue(cell.x)
        } else {
            (f32::from(cell.x.saturating_sub(w0)) / word_w).min(1.0)
        };
        let hue_t = (base + flow).min(1.0);
        let hue = theme.ink(hue_t);
        let col = f32::from(cell.x) - f32::from(w0);
        let (ch, style) = match cell.ink {
            Ink::Hatch => {
                let reach = ease_out(t / HATCH_IN) * f32::from(banner.width + 8);
                if f32::from(cell.x) + f32::from(5 - cell.y.min(5)) * 2.0 > reach {
                    continue;
                }
                (cell.ch, hue.add_modifier(Modifier::DIM))
            }
            Ink::Word | Ink::Shadow => {
                let shadow = cell.ink == Ink::Shadow;
                let behind = laser - col;
                if t < DECRYPT_FROM + noise(cell.x, cell.y, 3) * 160.0 {
                    continue;
                }
                if behind < 0.0 {
                    // Still encrypted: flickering dim noise.
                    if shadow {
                        continue;
                    }
                    let pick =
                        (noise(cell.x, cell.y, frame) * SCRAMBLE_GLYPHS.len() as f32) as usize;
                    let glyph = SCRAMBLE_GLYPHS[pick.min(SCRAMBLE_GLYPHS.len() - 1)];
                    (glyph, hue.add_modifier(Modifier::DIM))
                } else if shadow {
                    (cell.ch, hue.add_modifier(Modifier::DIM))
                } else {
                    // Freshly forged metal glows and cools over a few columns.
                    let heat = 1.0 - behind / 4.0;
                    let band = (t - SHINE_FROM) / SHINE_MS * (word_w + 16.0) - 8.0;
                    let shine = 1.0 - (col + f32::from(cell.y) * 1.5 - band).abs() / 3.0;
                    let glow = heat.max(shine);
                    let style = if glitch && noise(cell.y, 0, frame) > 0.4 {
                        theme.ink(1.0 - hue_t)
                    } else if glow > 0.0 {
                        theme.shine(hue_t, glow)
                    } else {
                        hue
                    };
                    if glitch && noise(cell.y, 1, frame) > 0.5 {
                        let shift = 1 + u16::from(noise(cell.y, 2, frame) > 0.5);
                        put(buf, x + shift, y, cell.ch, style);
                        continue;
                    }
                    (cell.ch, style)
                }
            }
            Ink::Label | Ink::Version => {
                let i = if cell.ink == Ink::Label {
                    cell.x.saturating_sub(w0)
                } else {
                    w1.saturating_sub(cell.x)
                };
                if t < LABEL_FROM + f32::from(i) * 16.0 {
                    continue;
                }
                (cell.ch, hue.add_modifier(Modifier::BOLD))
            }
            Ink::Subtitle => {
                if t < SUBTITLE_FROM + col * 8.0 {
                    continue;
                }
                (cell.ch, theme.muted)
            }
        };
        put(buf, x, y, ch, style);
    }

    if lasing {
        // The beam: a bright vertical line through the word rows.
        let lx = ox + w0 + laser.max(0.0) as u16;
        let beam = theme.shine((laser / word_w).clamp(0.0, 1.0), 1.0);
        for row in 1..5 {
            if !gone(lx, oy + row) {
                put(buf, lx, oy + row, '┃', beam);
            }
        }
    }
    // Sparks leave the beam with a random kick and fall under gravity.
    for k in 0..SPARKS {
        let born = LASER_FROM + (LASER_TO - LASER_FROM) * k as f32 / SPARKS as f32;
        let age = (t - born) / 1000.0;
        if !(0.0..SPARK_LIFE / 1000.0).contains(&age) {
            continue;
        }
        let head =
            ease_in_out((born - LASER_FROM) / (LASER_TO - LASER_FROM)) * (word_w + 2.0) - 1.0;
        let x0 = f32::from(ox + w0) + head;
        let y0 = f32::from(oy) + 1.0 + noise(k as u16, 0, 11) * 3.0;
        let vx = 8.0 - noise(k as u16, 1, 11) * 30.0;
        let vy = -4.0 - noise(k as u16, 2, 11) * 12.0;
        let (sx, sy) = (x0 + vx * age, y0 + vy * age + 0.5 * 60.0 * age * age);
        if sx < f32::from(area.left()) || sy < f32::from(area.top()) {
            continue;
        }
        let (sx, sy) = (sx as u16, sy as u16);
        let life = age * 1000.0 / SPARK_LIFE;
        let glyph = if life < 0.35 {
            '•'
        } else if life < 0.7 {
            '·'
        } else {
            '.'
        };
        if !gone(sx, sy) && buf.area.contains((sx, sy).into()) && buf[(sx, sy)].symbol() == " " {
            put(buf, sx, sy, glyph, theme.shine(1.0 - life, 1.0 - life));
        }
    }
}

/// Whether the screen is big enough for the splash.
pub fn splash_fits(area: Rect) -> bool {
    area.width >= SPLASH_MIN.0 && area.height >= SPLASH_MIN.1
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::*;
    use crate::config::TuiColorMode;

    fn frame_at(theme: &TuiTheme, t: u64) -> Buffer {
        let mut fx = Fx::default();
        fx.start_splash(
            "Telegram × Rust",
            "v0.1.2",
            "Fast, resumable Telegram transfers",
        );
        fx.advance(Duration::from_millis(t));
        let mut buf = Buffer::empty(Rect::new(0, 0, 90, 24));
        fx.render(&mut buf, theme);
        buf
    }

    #[test]
    fn splash_never_paints_backgrounds_and_mono_emits_no_color() {
        let color = TuiTheme::from_mode(TuiColorMode::Color).with_truecolor(true);
        let mono = TuiTheme::from_mode(TuiColorMode::Mono);
        for t in (0..1500).step_by(50) {
            for cell in frame_at(&color, t).content() {
                assert_eq!(cell.bg, Color::Reset);
            }
            for cell in frame_at(&mono, t).content() {
                assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
            }
        }
    }

    #[test]
    fn splash_settles_into_the_word_then_ends() {
        let theme = TuiTheme::from_mode(TuiColorMode::Mono);
        let settled: String = frame_at(&theme, 1000)
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(settled.contains('█') && settled.contains("Telegram × Rust"));
        assert!(!SCRAMBLE_GLYPHS[..10].iter().any(|g| settled.contains(*g)));
        let mut fx = Fx::default();
        fx.start_splash("", "", "");
        assert!(fx.is_live());
        fx.advance(Duration::from_millis(1600));
        assert!(!fx.is_live(), "the splash must end on its own");
        let mut buf = Buffer::empty(Rect::new(0, 0, 90, 24));
        buf.set_string(0, 0, "ui", Style::new());
        fx.render(&mut buf, &theme);
        assert_eq!(
            buf[(0, 0)].symbol(),
            "u",
            "a finished splash leaves the UI alone"
        );
    }
}
