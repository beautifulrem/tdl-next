//! Motion. Every effect is a pure function of elapsed time, so a frame at a given time is
//! reproducible in tests and nothing redraws once the effect ends.

use std::time::Duration;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use crate::theme::TuiTheme;

mod splash;
pub(crate) use splash::splash_fits;
use splash::{SPLASH_END, splash};

/// Frame interval while an effect runs.
pub(crate) const FRAME: Duration = Duration::from_millis(33);

const SCRAMBLE_GLYPHS: [char; 12] = ['▖', '▗', '▘', '▝', '▚', '▞', '▙', '▛', '▜', '▟', '▓', '▒'];

const TRANSITION: f32 = 280.0;
const TOAST: f32 = 300.0;
const FIREWORKS: f32 = 2000.0;

/// Screen regions the in-app effects act on, recorded while the UI renders.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Regions {
    pub body: Rect,
    pub footer: Option<Rect>,
    pub brand: Option<Rect>,
}

/// Running effects and their clock.
#[derive(Debug, Default)]
pub(crate) struct Fx {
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
    pub(crate) fn enable(&mut self) {
        self.enabled = true;
    }

    fn age(&self, start: Option<Duration>) -> Option<f32> {
        start.map(|s| ms(self.now - s))
    }

    /// Advances the effect clock and retires finished effects.
    pub(crate) fn advance(&mut self, dt: Duration) {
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
    pub(crate) fn start_splash(&mut self, label: &str, version: &str, subtitle: &str) {
        self.splash = Some(self.now);
        self.banner_text = (label.into(), version.into(), subtitle.into());
    }

    /// Ends the splash at once.
    pub(crate) fn skip_splash(&mut self) {
        self.splash = None;
    }

    /// A scanline sweeps down the new view, decrypting it.
    pub(crate) fn view_changed(&mut self) {
        if self.enabled && self.splash.is_none() {
            self.transition = Some(self.now);
        }
    }

    /// A new toast types itself in.
    pub(crate) fn toast_shown(&mut self) {
        if self.enabled {
            self.toast = Some(self.now);
        }
    }

    /// Celebrates a drained queue.
    pub(crate) fn fireworks(&mut self) {
        if self.enabled {
            self.fireworks = Some(self.now);
        }
    }

    /// Called after each frame: starts the plasma when an empty state appeared and drops
    /// it when none is on screen.
    pub(crate) fn end_frame(&mut self) {
        if self.plasma_wanted.replace(false) {
            if self.enabled && self.plasma.is_none() {
                self.plasma = Some(self.now);
            }
        } else {
            self.plasma = None;
        }
    }

    /// Whether the startup banner is still on screen.
    pub(crate) fn splash_showing(&self) -> bool {
        self.splash.is_some()
    }

    /// Whether an effect needs frames at [`FRAME`] pace.
    pub(crate) fn is_live(&self) -> bool {
        self.splash.is_some()
            || self.transition.is_some()
            || self.toast.is_some()
            || self.fireworks.is_some()
            || self.plasma.is_some()
    }

    /// Paints running effects over the finished UI frame.
    pub(crate) fn render(&self, buf: &mut Buffer, theme: &TuiTheme, regions: Regions) {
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
    pub(crate) fn plasma(&self, buf: &mut Buffer, theme: &TuiTheme, area: Rect, keep: (u16, u16)) {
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
pub(crate) fn rim_light(buf: &mut Buffer, theme: &TuiTheme) {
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
    buf.area.contains((x, y).into())
        && blank(x)
        && x.checked_sub(1).is_none_or(blank)
        && x.checked_add(1).is_none_or(blank)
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
        assert!(!open(&buf, u16::MAX, 0));
        assert!(open(&buf, 0, 0));
    }
}
