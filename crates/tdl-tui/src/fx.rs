//! Motion. Every effect is a pure function of elapsed time, so a frame at a given time is
//! reproducible in tests and nothing redraws once the effect ends.

use std::time::Duration;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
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

const TRANSITION: f32 = 280.0;
const TOAST: f32 = 300.0;
const FIREWORKS: f32 = 2000.0;

/// Screen regions the in-app effects act on, recorded while the UI renders.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Regions {
    pub body: Rect,
    pub footer: Option<Rect>,
    pub brand: Option<Rect>,
}

/// Running effects and their clock.
#[derive(Debug, Default)]
pub struct Fx {
    /// In-app effects run only when the run loop enables them (not in tests, not with
    /// `--no-animation`).
    enabled: bool,
    now: Duration,
    splash: Option<Duration>,
    banner_text: (String, String, String),
    transition: Option<Duration>,
    toast: Option<Duration>,
    fireworks: Option<Duration>,
    plasma: Option<Duration>,
    /// Set by empty states drawn this frame; read back after the frame.
    plasma_wanted: std::cell::Cell<bool>,
}

impl Fx {
    pub fn enable(&mut self) {
        self.enabled = true;
    }

    fn age(&self, start: Option<Duration>) -> Option<f32> {
        start.map(|s| ms(self.now - s))
    }

    /// Advances the effect clock and retires finished effects.
    pub fn advance(&mut self, dt: Duration) {
        self.now += dt;
        let over = |start: &mut Option<Duration>, len: f32, now: Duration| {
            if start.is_some_and(|s| ms(now - s) >= len) {
                *start = None;
            }
        };
        over(&mut self.splash, SPLASH_END, self.now);
        over(&mut self.transition, TRANSITION, self.now);
        over(&mut self.toast, TOAST, self.now);
        over(&mut self.fireworks, FIREWORKS, self.now);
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

    /// A scanline sweeps down the new view, decrypting it.
    pub fn view_changed(&mut self) {
        if self.enabled && self.splash.is_none() {
            self.transition = Some(self.now);
        }
    }

    /// A new toast types itself in.
    pub fn toast_shown(&mut self) {
        if self.enabled {
            self.toast = Some(self.now);
        }
    }

    /// Celebrates a drained queue.
    pub fn fireworks(&mut self) {
        if self.enabled {
            self.fireworks = Some(self.now);
        }
    }

    /// Called after each frame: starts the plasma when an empty state appeared and drops
    /// it when none is on screen.
    pub fn end_frame(&mut self) {
        if self.plasma_wanted.replace(false) {
            if self.enabled && self.plasma.is_none() {
                self.plasma = Some(self.now);
            }
        } else {
            self.plasma = None;
        }
    }

    /// Whether the startup banner is still on screen.
    pub fn splash_showing(&self) -> bool {
        self.splash.is_some()
    }

    /// Whether an effect needs frames at [`FRAME`] pace.
    pub fn is_live(&self) -> bool {
        self.splash.is_some()
            || self.transition.is_some()
            || self.toast.is_some()
            || self.fireworks.is_some()
            || self.plasma.is_some()
    }

    /// Paints running effects over the finished UI frame.
    pub fn render(&self, buf: &mut Buffer, theme: &TuiTheme, regions: Regions) {
        if let Some(t) = self.age(self.transition) {
            scanline(buf, theme, regions.body, t / TRANSITION);
            if let Some(brand) = regions.brand {
                sweep(buf, theme, brand, t / TRANSITION);
            }
        }
        if let (Some(t), Some(footer)) = (self.age(self.toast), regions.footer) {
            decrypt_row(buf, theme, footer, t / TOAST, (t / 40.0) as u32);
        }
        if let Some(t) = self.age(self.fireworks) {
            fireworks(buf, theme, regions.body, t);
        }
        if let Some(start) = self.splash {
            let (label, version, subtitle) = &self.banner_text;
            splash(buf, theme, ms(self.now - start), label, version, subtitle);
        }
    }

    /// Paints the empty-state plasma into the blank cells of `area`, keeping `keep` rows
    /// clear for the message.
    pub fn plasma(&self, buf: &mut Buffer, theme: &TuiTheme, area: Rect, keep: (u16, u16)) {
        self.plasma_wanted.set(true);
        if let Some(t) = self.age(self.plasma) {
            plasma(buf, theme, area, keep, t / 1000.0);
        }
    }
}

/// Rim light: on truecolor terminals every accent cell (focused borders, keys, the active
/// tab, bars) takes the brand gradient by column, so the whole frame shares one light.
/// Dimmed borders fade with their distance along the frame from a lit one, so an
/// unfocused panel brightens into the joint it shares with the focused panel.
pub fn rim_light(buf: &mut Buffer, theme: &TuiTheme) {
    if theme.gradient != crate::theme::Gradient::Rgb {
        return;
    }
    let glow = border_glow(buf);
    let area = buf.area;
    let span = f32::from(area.width.max(2) - 1);
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let i = buf.index_of(x, y);
            let cell = &mut buf[(x, y)];
            if cell.fg != Color::Cyan {
                continue;
            }
            let t = f32::from(x - area.x) / span;
            let style = match glow[i] {
                // `k` stays below 1, so the glow fades from the backdrop into the ink.
                Some(k) => cell
                    .style()
                    .patch(theme.glow(t, k))
                    .remove_modifier(Modifier::DIM),
                None => cell.style().patch(theme.ink(t)),
            };
            cell.set_style(style);
        }
    }
}

/// Which ways a panel-frame glyph connects: up, right, down, left. Heavy lines belong to
/// progress bars and are left out.
fn arms(cell: &ratatui::buffer::Cell) -> Option<[bool; 4]> {
    if cell.fg != Color::Cyan {
        return None;
    }
    Some(match cell.symbol() {
        "─" => [false, true, false, true],
        "│" => [true, false, true, false],
        "╭" => [false, true, true, false],
        "╮" => [false, false, true, true],
        "╰" => [true, true, false, false],
        "╯" => [true, false, false, true],
        "├" => [true, true, true, false],
        "┤" => [true, false, true, true],
        "┬" => [false, true, true, true],
        "┴" => [true, true, false, true],
        "┼" => [true; 4],
        _ => return None,
    })
}

/// Brightness in `0..=1` for each dimmed frame cell, from its path length along the frame
/// to the nearest lit one (a column costs 1, a row 2, titles on an edge are stepped over).
/// Cells that are not dimmed frame glyphs get `None`.
fn border_glow(buf: &Buffer) -> Vec<Option<f32>> {
    const REACH: f32 = 40.0;
    const FLOOR: f32 = 0.18;
    let area = buf.area;
    let arms: Vec<Option<[bool; 4]>> = buf.content.iter().map(arms).collect();
    let mut dist = vec![u32::MAX; arms.len()];
    let mut queue = std::collections::BinaryHeap::new();
    for (i, cell) in buf.content.iter().enumerate() {
        if arms[i].is_some() && !cell.modifier.contains(Modifier::DIM) {
            dist[i] = 0;
            queue.push(std::cmp::Reverse((0, i)));
        }
    }
    while let Some(std::cmp::Reverse((d, i))) = queue.pop() {
        if d > dist[i] {
            continue;
        }
        let Some([up, right, down, left]) = arms[i] else {
            continue;
        };
        let (x, y) = buf.pos_of(i);
        let mut step = |j: usize, cost: u32, arm: usize| {
            if arms[j].is_some_and(|a| a[arm]) && d + cost < dist[j] {
                dist[j] = d + cost;
                queue.push(std::cmp::Reverse((d + cost, j)));
            }
        };
        if up && y > area.top() {
            step(buf.index_of(x, y - 1), 2, 2);
        }
        if down && y + 1 < area.bottom() {
            step(buf.index_of(x, y + 1), 2, 0);
        }
        // Along an edge, skip over a title to the frame glyph on its far side.
        for (go, dir, arm) in [(right, 1i32, 3), (left, -1, 1)] {
            if !go {
                continue;
            }
            let mut nx = i32::from(x) + dir;
            while (i32::from(area.left())..i32::from(area.right())).contains(&nx) {
                let j = buf.index_of(nx as u16, y);
                if arms[j].is_some() {
                    step(j, nx.abs_diff(i32::from(x)), arm);
                    break;
                }
                nx += dir;
            }
        }
    }
    buf.content
        .iter()
        .enumerate()
        .map(|(i, cell)| {
            (arms[i].is_some() && cell.modifier.contains(Modifier::DIM)).then(|| {
                let near = (1.0 - dist[i] as f32 / REACH).clamp(0.0, 1.0);
                FLOOR + (1.0 - FLOOR) * near * near * (3.0 - 2.0 * near)
            })
        })
        .collect()
}

/// A space with nothing drawn in it; a reversed space belongs to a selection bar.
fn empty(buf: &Buffer, x: u16, y: u16) -> bool {
    let cell = &buf[(x, y)];
    cell.symbol() == " " && !cell.modifier.contains(Modifier::REVERSED)
}

/// An empty cell with empty neighbors, so effects never land inside a line of text.
fn open(buf: &Buffer, x: u16, y: u16) -> bool {
    let blank = |x: u16| !buf.area.contains((x, y).into()) || empty(buf, x, y);
    buf.area.contains((x, y).into()) && blank(x) && blank(x.wrapping_sub(1)) && blank(x + 1)
}

fn scramble(x: u16, y: u16, frame: u32) -> char {
    let pick = (noise(x, y, frame) * SCRAMBLE_GLYPHS.len() as f32) as usize;
    SCRAMBLE_GLYPHS[pick.min(SCRAMBLE_GLYPHS.len() - 1)]
}

/// Hologram boot: rows below a bright scanline still show encrypted noise.
fn scanline(buf: &mut Buffer, theme: &TuiTheme, area: Rect, p: f32) {
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }
    let scan = area.y + (ease_out(p) * f32::from(area.height)) as u16;
    let frame = (p * 12.0) as u32;
    let span = f32::from(area.width.max(2) - 1);
    for y in scan..area.bottom() {
        for x in area.left()..area.right() {
            let hue = f32::from(x - area.x) / span;
            let cell = &mut buf[(x, y)];
            if y == scan {
                if cell.symbol() == " " {
                    cell.set_char('─');
                }
                cell.set_style(Style::reset().patch(theme.shine(hue, 0.8)));
            } else if cell.symbol() == " " || noise(x, y, frame) < 0.45 {
                cell.reset();
            } else {
                cell.set_char(scramble(x, y, frame))
                    .set_style(Style::reset().patch(theme.ink(hue).add_modifier(Modifier::DIM)));
            }
        }
    }
}

/// A light band crossing `area` once.
fn sweep(buf: &mut Buffer, theme: &TuiTheme, area: Rect, p: f32) {
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }
    let band = p * f32::from(area.width + 6) - 3.0;
    let span = f32::from(area.width.max(2) - 1);
    for x in area.left()..area.right() {
        let strength = 1.0 - (f32::from(x - area.x) - band).abs() / 2.5;
        if strength > 0.0 {
            let hue = f32::from(x - area.x) / span;
            let cell = &mut buf[(x, area.y)];
            let style = cell.style().patch(theme.shine(hue, strength));
            cell.set_style(style);
        }
    }
}

/// Text left of the reveal point shows; the rest flickers as noise.
fn decrypt_row(buf: &mut Buffer, theme: &TuiTheme, area: Rect, p: f32, frame: u32) {
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }
    let reveal = area.x + (ease_out(p) * f32::from(area.width)) as u16;
    for x in reveal..area.right() {
        let cell = &mut buf[(x, area.y)];
        if cell.symbol() != " " {
            cell.set_char(scramble(x, area.y, frame))
                .set_style(Style::reset().patch(theme.muted));
        }
    }
}

/// Three rockets rise and burst into sparks that fall under gravity, drawn only into blank
/// cells so no data is covered.
fn fireworks(buf: &mut Buffer, theme: &TuiTheme, area: Rect, t: f32) {
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }
    const BURSTS: [(f32, f32, f32, f32); 3] = [
        (0.0, 0.28, 0.35, 0.1),
        (330.0, 0.62, 0.25, 0.55),
        (650.0, 0.82, 0.42, 0.9),
    ];
    const RISE: f32 = 260.0;
    const PARTICLES: u16 = 30;
    let (w, h) = (f32::from(area.width), f32::from(area.height));
    // Judge free space on the UI as drawn, not on sparks placed this frame.
    let ui = buf.clone();
    let mut dot = |x: f32, y: f32, ch: char, style: Style| {
        if x < f32::from(area.left()) || y < f32::from(area.top()) {
            return;
        }
        let (x, y) = (x as u16, y as u16);
        if area.contains((x, y).into()) && open(&ui, x, y) {
            put(buf, x, y, ch, style);
        }
    };
    for (k, &(at, fx, fy, hue)) in BURSTS.iter().enumerate() {
        let age = t - at;
        let (cx, cy) = (f32::from(area.x) + w * fx, f32::from(area.y) + h * fy);
        if (0.0..RISE).contains(&age) {
            let y =
                f32::from(area.bottom()) - (f32::from(area.bottom()) - cy) * ease_out(age / RISE);
            dot(cx, y, '•', theme.shine(hue, 0.6));
            dot(cx, y + 1.0, '·', theme.ink(hue).add_modifier(Modifier::DIM));
            continue;
        }
        let age = (age - RISE) / 1000.0;
        if !(0.0..1.2).contains(&age) {
            continue;
        }
        for i in 0..PARTICLES {
            let angle = std::f32::consts::TAU * f32::from(i) / f32::from(PARTICLES)
                + noise(i, k as u16, 5) * 0.3;
            let speed = 9.0 + noise(i, k as u16, 6) * 7.0;
            // Cells are about twice as tall as wide.
            let x = cx + angle.cos() * speed * 2.0 * age;
            let y = cy + angle.sin() * speed * age + 7.0 * age * age;
            let life = age / 1.2;
            let ch = if life < 0.3 {
                '*'
            } else if life < 0.6 {
                '+'
            } else {
                '·'
            };
            let mut style = theme.shine((hue + f32::from(i) / 120.0).min(1.0), 1.0 - life * 1.6);
            if life > 0.6 {
                style = theme.ink(hue).add_modifier(Modifier::DIM);
            }
            dot(x, y, ch, style);
        }
    }
}

/// Classic demoscene plasma, sampled sparsely into dots so it reads as texture, not noise.
fn plasma(buf: &mut Buffer, theme: &TuiTheme, area: Rect, keep: (u16, u16), t: f32) {
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }
    let (cx, cy) = (f32::from(area.width) / 2.0, f32::from(area.height) / 2.0);
    for y in area.top()..area.bottom() {
        if (keep.0..=keep.1).contains(&y) {
            continue;
        }
        for x in area.left()..area.right() {
            let (fx, fy) = (f32::from(x - area.x), f32::from(y - area.y) * 2.0);
            let v = (fx * 0.11 + t * 0.9).sin()
                + (fy * 0.17 - t * 0.6).sin()
                + ((fx + fy) * 0.07 + t * 0.4).sin()
                + (((fx - cx).powi(2) + (fy - cy * 2.0).powi(2)).sqrt() * 0.12 - t).sin();
            let v = (v + 4.0) / 8.0;
            let ch = match v {
                v if v > 0.82 => '•',
                v if v > 0.72 => '∙',
                v if v > 0.64 => '·',
                _ => continue,
            };
            if open(buf, x, y) {
                put(buf, x, y, ch, theme.ink(v).add_modifier(Modifier::DIM));
            }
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
        let base = banner.cell_hue(cell);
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
                    (
                        scramble(cell.x, cell.y, frame),
                        hue.add_modifier(Modifier::DIM),
                    )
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
        if !gone(sx, sy) && buf.area.contains((sx, sy).into()) && empty(buf, sx, sy) {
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

    #[test]
    fn dim_borders_brighten_toward_the_lit_panel() {
        use ratatui::symbols::merge::MergeStrategy;
        use ratatui::widgets::{Block, BorderType, Widget};
        let theme = TuiTheme::from_mode(TuiColorMode::Color).with_truecolor(true);
        let area = Rect::new(0, 0, 80, 6);
        let mut buf = Buffer::empty(area);
        let block = |style: Style| {
            Block::bordered()
                .border_type(BorderType::Rounded)
                .merge_borders(MergeStrategy::Fuzzy)
                .border_style(style)
        };
        block(theme.accent.add_modifier(Modifier::DIM)).render(Rect::new(0, 0, 41, 6), &mut buf);
        block(theme.accent).render(Rect::new(40, 0, 40, 6), &mut buf);
        let glow = border_glow(&buf);
        let k = |x: u16| glow[buf.index_of(x, 5)].expect("dim frame cell");
        assert!(k(39) > 0.9, "bright at the joint: {}", k(39));
        assert!(k(39) > k(20) && k(20) > k(1), "fades with distance");
        assert!(
            glow[buf.index_of(60, 5)].is_none(),
            "the lit panel keeps its own light"
        );
        rim_light(&mut buf, &theme);
        assert!(
            !buf[(1, 5)].modifier.contains(Modifier::DIM),
            "the fade replaces dim"
        );
    }

    #[test]
    fn fireworks_leave_the_selection_bar_alone() {
        let theme = TuiTheme::from_mode(TuiColorMode::Color);
        let area = Rect::new(0, 0, 60, 20);
        let mut buf = Buffer::empty(area);
        buf.set_style(area, Style::new().add_modifier(Modifier::REVERSED));
        let before = buf.clone();
        for t in (0..2000).step_by(50) {
            fireworks(&mut buf, &theme, area, t as f32);
        }
        assert_eq!(
            buf, before,
            "reversed spaces are a selection, not free space"
        );
    }

    fn frame_at(theme: &TuiTheme, t: u64) -> Buffer {
        let mut fx = Fx::default();
        fx.start_splash(
            "Telegram × Rust",
            "v0.1.6",
            "Fast, resumable Telegram transfers",
        );
        fx.advance(Duration::from_millis(t));
        let mut buf = Buffer::empty(Rect::new(0, 0, 90, 24));
        fx.render(&mut buf, theme, Regions::default());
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
        fx.render(&mut buf, &theme, Regions::default());
        assert_eq!(
            buf[(0, 0)].symbol(),
            "u",
            "a finished splash leaves the UI alone"
        );
    }

    #[test]
    fn in_app_effects_wait_for_enable_and_never_cover_text() {
        let mut fx = Fx::default();
        fx.view_changed();
        fx.fireworks();
        assert!(!fx.is_live(), "effects stay off until enabled");

        fx.enable();
        fx.fireworks();
        let area = Rect::new(0, 0, 60, 16);
        let regions = Regions {
            body: area,
            ..Regions::default()
        };
        for (mode, truecolor) in [(TuiColorMode::Color, true), (TuiColorMode::Mono, false)] {
            let theme = TuiTheme::from_mode(mode).with_truecolor(truecolor);
            let mut fx = Fx::default();
            fx.enable();
            fx.fireworks();
            for step in 0..60 {
                fx.advance(Duration::from_millis(33));
                let mut buf = Buffer::empty(area);
                buf.set_string(2, 5, "keep me", Style::new());
                fx.plasma(&mut buf, &theme, area, (0, 0));
                fx.render(&mut buf, &theme, regions);
                fx.end_frame();
                let row: String = (2..9).map(|x| buf[(x, 5)].symbol().to_string()).collect();
                assert_eq!(row, "keep me", "step {step}");
                for cell in buf.content() {
                    assert_eq!(cell.bg, Color::Reset);
                    if mode == TuiColorMode::Mono {
                        assert_eq!(cell.fg, Color::Reset);
                    }
                }
            }
            assert!(fx.is_live(), "plasma keeps drifting for a while");
        }
    }

    #[test]
    fn effects_do_not_panic_on_zero_height_or_out_of_bounds_regions() {
        let theme = TuiTheme::from_mode(TuiColorMode::Color).with_truecolor(true);
        let mut fx = Fx::default();
        fx.enable();
        fx.view_changed();
        fx.toast_shown();
        fx.fireworks();
        fx.advance(Duration::from_millis(50));
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 3));
        let oob_regions = Regions {
            body: Rect::new(0, 1, 40, 2),
            footer: Some(Rect::new(0, 3, 40, 0)),
            brand: Some(Rect::new(0, 5, 10, 0)),
        };
        fx.plasma(&mut buf, &theme, Rect::new(0, 3, 40, 0), (0, 0));
        fx.render(&mut buf, &theme, oob_regions);
        fx.end_frame();
    }
}
