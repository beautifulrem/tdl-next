//! The tdl-next look shared by the CLI and the TUI: the banner, the gradient, and status
//! glyphs. Plain data only; each front end maps it onto its own color type.

use crate::TransferState;

pub type Rgb = (u8, u8, u8);

const TELEGRAM_BLUE: Rgb = (0x2A, 0xAB, 0xEE);
const RUST_ORANGE: Rgb = (0xE5, 0x53, 0x3A);

/// The four named ANSI colors that stand in for the gradient without truecolor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Named {
    Cyan,
    Blue,
    Magenta,
    Red,
}

/// Telegram blue to Rust orange along `t` in `0..=1`. The hue climbs through violet and
/// pink so the middle stays saturated instead of going gray.
pub fn gradient(t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let (h0, s0, v0) = to_hsv(TELEGRAM_BLUE);
    let (h1, s1, v1) = to_hsv(RUST_ORANGE);
    let h1 = if h1 < h0 { h1 + 360.0 } else { h1 };
    from_hsv(
        (h0 + (h1 - h0) * t) % 360.0,
        s0 + (s1 - s0) * t,
        v0 + (v1 - v0) * t,
    )
}

/// The named color nearest to [`gradient`] at `t`.
pub fn gradient_named(t: f32) -> Named {
    match t {
        t if t < 0.2 => Named::Cyan,
        t if t < 0.45 => Named::Blue,
        t if t < 0.75 => Named::Magenta,
        _ => Named::Red,
    }
}

/// Whether a `NO_COLOR` value disables color: any non-empty value does.
pub fn no_color(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

/// Whether a `COLORTERM` value promises 24-bit color.
pub fn truecolor(colorterm: Option<&str>) -> bool {
    colorterm
        .is_some_and(|v| v.eq_ignore_ascii_case("truecolor") || v.eq_ignore_ascii_case("24bit"))
}

fn to_hsv((r, g, b): Rgb) -> (f32, f32, f32) {
    let (r, g, b) = (
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
    );
    let max = r.max(g).max(b);
    let d = max - r.min(g).min(b);
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        60.0 * ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    (h, if max == 0.0 { 0.0 } else { d / max }, max)
}

fn from_hsv(h: f32, s: f32, v: f32) -> Rgb {
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let (r, g, b) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let byte = |f: f32| ((f + v - c) * 255.0).round().clamp(0.0, 255.0) as u8;
    (byte(r), byte(g), byte(b))
}

pub const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
pub const BAR_FULL: &str = "━";
pub const BAR_HALF: &str = "╸";
pub const BAR_EMPTY: &str = "─";

/// Spinner frame for a tick counter.
pub fn spinner(frame: u64) -> &'static str {
    SPINNER[(frame % SPINNER.len() as u64) as usize]
}

/// Full cells, whether a half cell follows, and empty cells for a `width`-cell bar.
pub fn bar_cells(ratio: f64, width: usize) -> (usize, bool, usize) {
    let halves = (ratio.clamp(0.0, 1.0) * width as f64 * 2.0).round() as usize;
    let (full, half) = (halves / 2, halves % 2 == 1);
    (full, half, width.saturating_sub(full + usize::from(half)))
}

/// One-cell glyph for a transfer state; running states spin with `frame`.
pub fn state_glyph(state: TransferState, frame: u64) -> &'static str {
    match state {
        TransferState::Running | TransferState::Resolving => spinner(frame),
        TransferState::Queued => "○",
        TransferState::Paused => "‖",
        TransferState::WaitingRateLimit => "◷",
        TransferState::Failed => "✗",
        TransferState::Completed => "✓",
        TransferState::Canceled => "⊘",
    }
}

/// How strongly a transfer state should be emphasized. Front ends map these tones onto
/// their own color types so the CLI and the TUI never disagree about semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateTone {
    Active,
    Ok,
    Error,
    Warn,
    Muted,
}

/// The tone of a transfer state: running states are active, completion is ok, failure is
/// an error, paused and rate-limited are warnings, and queued or canceled are muted.
pub fn state_tone(state: TransferState) -> StateTone {
    match state {
        TransferState::Running | TransferState::Resolving => StateTone::Active,
        TransferState::Completed => StateTone::Ok,
        TransferState::Failed => StateTone::Error,
        TransferState::Paused | TransferState::WaitingRateLimit => StateTone::Warn,
        TransferState::Queued | TransferState::Canceled => StateTone::Muted,
    }
}

/// Plain-language state name.
pub const fn state_label(state: TransferState) -> &'static str {
    match state {
        TransferState::Queued => "queued",
        TransferState::Resolving => "starting",
        TransferState::Running => "running",
        TransferState::Paused => "paused",
        TransferState::WaitingRateLimit => "rate limited",
        TransferState::Failed => "failed",
        TransferState::Completed => "done",
        TransferState::Canceled => "canceled",
    }
}

/// Six-pixel-tall letters; two pixel rows share one terminal row through half blocks.
const FONT: [(char, [&str; 6]); 7] = [
    (
        'T',
        ["######", "..##..", "..##..", "..##..", "..##..", "..##.."],
    ),
    (
        'D',
        ["#####.", "##..##", "##..##", "##..##", "##..##", "#####."],
    ),
    (
        'L',
        ["##....", "##....", "##....", "##....", "##....", "######"],
    ),
    ('-', ["....", "....", "####", "....", "....", "...."]),
    (
        'N',
        ["##..##", "###.##", "######", "##.###", "##..##", "##..##"],
    ),
    (
        'E',
        ["######", "##....", "#####.", "##....", "##....", "######"],
    ),
    (
        'X',
        ["##..##", "##..##", ".####.", ".####.", "##..##", "##..##"],
    ),
];
/// The block-letter wordmark spelled out by the banner font.
pub const WORDMARK: &str = "TDL-NEXT";
/// Brand label shown alongside the wordmark in CLI help, `tdln version`, and the TUI splash.
pub const LABEL: &str = "Telegram × Rust";
/// Short tagline shown under the banner in `tdln version` and the TUI splash.
pub const TAGLINE: &str = "Fast, resumable Telegram media transfers";
const HATCH_LEFT: u16 = 5;
const MARGIN: u16 = 2;

/// What a banner cell draws, so front ends can color and animate each part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ink {
    Word,
    Shadow,
    Hatch,
    Label,
    Version,
    Subtitle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BannerCell {
    pub x: u16,
    pub y: u16,
    pub ch: char,
    pub ink: Ink,
}

/// The startup banner: the block word with a dithered drop shadow, diagonal hatching on
/// both sides, a label and version above, and a subtitle below.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Banner {
    pub width: u16,
    pub height: u16,
    /// Columns covered by the word, for gradients that span only the letters.
    pub word: (u16, u16),
    pub cells: Vec<BannerCell>,
}

/// Word pixels plus a shadow one pixel right and one down: `#` ink, `s` shadow.
fn word_pixels() -> Vec<Vec<u8>> {
    let mut rows = vec![Vec::new(); 6];
    for ch in WORDMARK.chars() {
        let glyph = FONT
            .iter()
            .find(|(c, _)| *c == ch)
            .map_or(&FONT[3].1, |(_, g)| g);
        for (row, line) in rows.iter_mut().zip(glyph) {
            row.extend(line.bytes());
            row.push(b'.');
        }
    }
    let width = rows[0].len();
    let mut px = vec![vec![b'.'; width + 1]; 8];
    for (y, row) in rows.iter().enumerate() {
        for (x, &p) in row.iter().enumerate() {
            if p == b'#' {
                px[y][x] = b'#';
            }
        }
    }
    for y in (1..8).rev() {
        for x in (1..=width).rev() {
            if px[y][x] == b'.' && px[y - 1][x - 1] == b'#' {
                px[y][x] = b's';
            }
        }
    }
    px
}

impl Banner {
    #[cfg(test)]
    fn word_width() -> u16 {
        u16::try_from(word_pixels()[0].len()).unwrap_or(u16::MAX)
    }

    /// Lays the banner out across `width` columns, or `None` when the word does not fit.
    /// The left hatching is dropped first on narrow terminals.
    pub fn new(width: u16, label: &str, version: &str, subtitle: &str) -> Option<Self> {
        let px = word_pixels();
        let ww = u16::try_from(px[0].len()).unwrap_or(u16::MAX);
        let left = if width >= HATCH_LEFT + 2 * MARGIN + ww + 4 {
            HATCH_LEFT + MARGIN
        } else if width >= ww + 2 {
            1
        } else {
            return None;
        };
        let right = left + ww + MARGIN;
        let mut cells = Vec::new();
        let mut put = |x: u16, y: u16, ch: char, ink: Ink| {
            if x < width && ch != ' ' {
                cells.push(BannerCell { x, y, ch, ink });
            }
        };
        for y in 0..4u16 {
            for x in 0..ww {
                let (top, bottom) = (
                    px[usize::from(y) * 2][usize::from(x)],
                    px[usize::from(y) * 2 + 1][usize::from(x)],
                );
                let (ch, ink) = match (top, bottom) {
                    (b'#', b'#') => ('█', Ink::Word),
                    (b'#', _) => ('▀', Ink::Word),
                    (_, b'#') => ('▄', Ink::Word),
                    (b's', _) | (_, b's') => ('░', Ink::Shadow),
                    _ => continue,
                };
                put(left + x, y + 1, ch, ink);
            }
        }
        for y in 0..5u16 {
            if left > MARGIN {
                for x in 0..HATCH_LEFT {
                    put(x, y, '╱', Ink::Hatch);
                }
            }
            for x in right..width {
                put(x, y, '╱', Ink::Hatch);
            }
        }
        let room = usize::from(ww);
        let fits = label.chars().count() + version.chars().count() < room;
        for (i, ch) in label.chars().take(room).enumerate() {
            put(left + i as u16, 0, ch, Ink::Label);
        }
        if fits {
            let start = left + ww - 1 - version.chars().count() as u16;
            for (i, ch) in version.chars().enumerate() {
                put(start + i as u16, 0, ch, Ink::Version);
            }
        }
        let room = usize::from(width.saturating_sub(left));
        for (i, ch) in subtitle.chars().take(room).enumerate() {
            put(left + i as u16, 5, ch, Ink::Subtitle);
        }
        Some(Self {
            width,
            height: 6,
            word: (left, left + ww),
            cells,
        })
    }

    /// Gradient position of column `x`, spanning the full banner width.
    fn hue(&self, x: u16) -> f32 {
        f32::from(x) / f32::from(self.width.max(2) - 1)
    }

    /// Gradient position of a cell: letters span the whole gradient across the word,
    /// while the hatching runs it across the banner.
    pub fn cell_hue(&self, cell: &BannerCell) -> f32 {
        let (w0, w1) = self.word;
        let word_w = f32::from(w1.saturating_sub(w0).max(1));
        match cell.ink {
            Ink::Hatch => self.hue(cell.x),
            _ => (f32::from(cell.x.saturating_sub(w0)) / word_w).min(1.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::display_width;

    #[test]
    fn gradient_runs_from_telegram_blue_to_rust_orange() {
        assert_eq!(gradient(0.0), TELEGRAM_BLUE);
        assert_eq!(gradient(1.0), RUST_ORANGE);
        let (r, g, b) = gradient(0.5);
        assert!(
            r > g && b > g,
            "middle should be violet or pink, got {r} {g} {b}"
        );
    }

    #[test]
    fn banner_glyphs_are_single_cells_and_stay_inside_its_box() {
        for width in [Banner::word_width() + 2, 80, 120] {
            let banner = Banner::new(width, "Telegram × Rust", "v9.9.9", "subtitle").expect("fits");
            for cell in &banner.cells {
                assert_eq!(display_width(&cell.ch.to_string()), 1, "{:?}", cell.ch);
                assert!(cell.x < banner.width && cell.y < banner.height);
            }
            assert!(banner.cells.iter().any(|c| c.ink == Ink::Word));
        }
        assert!(Banner::new(Banner::word_width(), "", "", "").is_none());
    }

    #[test]
    fn state_tone_covers_every_transfer_state() {
        let cases = [
            (TransferState::Queued, StateTone::Muted),
            (TransferState::Resolving, StateTone::Active),
            (TransferState::Running, StateTone::Active),
            (TransferState::Paused, StateTone::Warn),
            (TransferState::WaitingRateLimit, StateTone::Warn),
            (TransferState::Failed, StateTone::Error),
            (TransferState::Completed, StateTone::Ok),
            (TransferState::Canceled, StateTone::Muted),
        ];
        assert_eq!(cases.len(), 8);
        for (state, tone) in cases {
            assert_eq!(state_tone(state), tone, "{state:?}");
        }
    }

    #[test]
    fn no_color_is_set_only_by_a_non_empty_value() {
        assert!(no_color(Some("1")));
        assert!(no_color(Some("anything")));
        assert!(!no_color(Some("")));
        assert!(!no_color(None));
    }

    #[test]
    fn glyph_tables_are_single_cells() {
        for g in SPINNER
            .iter()
            .chain(&[BAR_FULL, BAR_HALF, BAR_EMPTY, "○", "‖", "◷", "✗", "✓", "⊘"])
        {
            assert_eq!(display_width(g), 1, "{g}");
        }
        assert_eq!(bar_cells(0.25, 10), (2, true, 7));
        assert_eq!(bar_cells(1.0, 4), (4, false, 0));
    }
}
