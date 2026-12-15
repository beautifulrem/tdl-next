use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use tdl_core::brand::{Banner, Ink};

use super::{ease_in_out, ease_out, empty, noise, put, scramble};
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
pub(super) const SPLASH_END: f32 = 1600.0;
/// The splash needs this much room; smaller terminals start straight in the UI.
const SPLASH_MIN: (u16, u16) = (60, 14);

#[derive(Clone, Copy)]
struct SplashFrame {
    ox: u16,
    oy: u16,
    t: f32,
    frame: u32,
    laser: f32,
    flow: f32,
    glitch: bool,
    lasing: bool,
}

/// The startup banner. Hatching sweeps in while the word sits encrypted as dim noise; a
/// laser crosses it left to right, forging each column white-hot and throwing sparks that
/// fall under gravity; a light band shimmers over the finished word while the gradient
/// flows into place; then the whole screen dissolves into the UI.
pub(super) fn splash(
    buf: &mut Buffer,
    theme: &TuiTheme,
    t: f32,
    label: &str,
    version: &str,
    subtitle: &str,
) {
    let area = buf.area;
    let width = area.width.saturating_sub(4).min(100);
    let Some(banner) = Banner::new(width, label, version, subtitle) else {
        return;
    };
    let ox = area.x + (area.width - banner.width) / 2;
    let oy = area.y + area.height.saturating_sub(banner.height + 2) / 2;
    let dissolve = ((t - DISSOLVE_FROM) / (SPLASH_END - DISSOLVE_FROM)).clamp(0.0, 1.0);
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
    let sf = SplashFrame {
        ox,
        oy,
        t,
        frame: (t / 40.0) as u32,
        // Laser head, in columns from the word's left edge.
        laser: ease_in_out((t - LASER_FROM) / (LASER_TO - LASER_FROM)) * (word_w + 2.0) - 1.0,
        // Color flow: the gradient slides into place as the word cools.
        flow: (1.0 - ((t - LASER_FROM) / (DISSOLVE_FROM - LASER_FROM)).clamp(0.0, 1.0)) * 0.45,
        glitch: (GLITCH.0..GLITCH.1).contains(&t),
        lasing: (LASER_FROM..LASER_TO).contains(&t),
    };

    render_banner_cells(buf, &banner, theme, sf, &gone);
    render_laser_and_sparks(buf, theme, area, w0, word_w, sf, &gone);
}

fn render_banner_cells(
    buf: &mut Buffer,
    banner: &Banner,
    theme: &TuiTheme,
    sf: SplashFrame,
    gone: &impl Fn(u16, u16) -> bool,
) {
    let (w0, w1) = banner.word;
    let word_w = f32::from(w1 - w0).max(1.0);
    for cell in &banner.cells {
        let (x, y) = (sf.ox + cell.x, sf.oy + cell.y);
        if gone(x, y) {
            continue;
        }
        let base = banner.cell_hue(cell);
        let hue_t = (base + sf.flow).min(1.0);
        let hue = theme.ink(hue_t);
        let col = f32::from(cell.x) - f32::from(w0);
        let (ch, style) = match cell.ink {
            Ink::Hatch => {
                let reach = ease_out(sf.t / HATCH_IN) * f32::from(banner.width + 8);
                if f32::from(cell.x) + f32::from(5 - cell.y.min(5)) * 2.0 > reach {
                    continue;
                }
                (cell.ch, hue.add_modifier(Modifier::DIM))
            }
            Ink::Word | Ink::Shadow => {
                let shadow = cell.ink == Ink::Shadow;
                let behind = sf.laser - col;
                if sf.t < DECRYPT_FROM + noise(cell.x, cell.y, 3) * 160.0 {
                    continue;
                }
                if behind < 0.0 {
                    // Still encrypted: flickering dim noise.
                    if shadow {
                        continue;
                    }
                    (
                        scramble(cell.x, cell.y, sf.frame),
                        hue.add_modifier(Modifier::DIM),
                    )
                } else if shadow {
                    (cell.ch, hue.add_modifier(Modifier::DIM))
                } else {
                    // Freshly forged metal glows and cools over a few columns.
                    let heat = 1.0 - behind / 4.0;
                    let band = (sf.t - SHINE_FROM) / SHINE_MS * (word_w + 16.0) - 8.0;
                    let shine = 1.0 - (col + f32::from(cell.y) * 1.5 - band).abs() / 3.0;
                    let glow = heat.max(shine);
                    let style = if sf.glitch && noise(cell.y, 0, sf.frame) > 0.4 {
                        theme.ink(1.0 - hue_t)
                    } else if glow > 0.0 {
                        theme.shine(hue_t, glow)
                    } else {
                        hue
                    };
                    if sf.glitch && noise(cell.y, 1, sf.frame) > 0.5 {
                        let shift = 1 + u16::from(noise(cell.y, 2, sf.frame) > 0.5);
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
                if sf.t < LABEL_FROM + f32::from(i) * 16.0 {
                    continue;
                }
                (cell.ch, hue.add_modifier(Modifier::BOLD))
            }
            Ink::Subtitle => {
                if sf.t < SUBTITLE_FROM + col * 8.0 {
                    continue;
                }
                (cell.ch, theme.muted)
            }
        };
        put(buf, x, y, ch, style);
    }
}

fn render_laser_and_sparks(
    buf: &mut Buffer,
    theme: &TuiTheme,
    area: Rect,
    w0: u16,
    word_w: f32,
    sf: SplashFrame,
    gone: &impl Fn(u16, u16) -> bool,
) {
    if sf.lasing {
        // The beam: a bright vertical line through the word rows.
        let lx = sf.ox + w0 + sf.laser.max(0.0) as u16;
        let beam = theme.shine((sf.laser / word_w).clamp(0.0, 1.0), 1.0);
        for row in 1..5 {
            if !gone(lx, sf.oy + row) {
                put(buf, lx, sf.oy + row, '┃', beam);
            }
        }
    }
    // Sparks leave the beam with a random kick and fall under gravity.
    for k in 0..SPARKS {
        let born = LASER_FROM + (LASER_TO - LASER_FROM) * k as f32 / SPARKS as f32;
        let age = (sf.t - born) / 1000.0;
        if !(0.0..SPARK_LIFE / 1000.0).contains(&age) {
            continue;
        }
        let head =
            ease_in_out((born - LASER_FROM) / (LASER_TO - LASER_FROM)) * (word_w + 2.0) - 1.0;
        let x0 = f32::from(sf.ox + w0) + head;
        let y0 = f32::from(sf.oy) + 1.0 + noise(k as u16, 0, 11) * 3.0;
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
        if !gone(sx, sy) && buf.area.contains((sx, sy).into()) && empty(buf, sx, sy) {
            put(buf, sx, sy, glyph, theme.shine(1.0 - life, 1.0 - life));
        }
    }
}

/// Whether the screen is big enough for the splash.
pub(crate) fn splash_fits(area: Rect) -> bool {
    area.width >= SPLASH_MIN.0 && area.height >= SPLASH_MIN.1
}
