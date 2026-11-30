use std::io::{self, Write};
use std::time::Duration;

use serde::Serialize;
use tdl_core::brand::{Banner, Ink as Part};

use crate::cli::VersionArgs;
use crate::exit_code::CliError;
use crate::output::{
    OutputConfig, write_stdout_json_pretty, write_stdout_jsonl_item, write_stdout_str,
};
use crate::style::{Ink, Paint};

#[derive(Debug, Serialize)]
struct VersionInfo {
    name: &'static str,
    version: &'static str,
    os: &'static str,
    arch: &'static str,
    repository: &'static str,
}

pub const LABEL: &str = "Telegram × Rust";
pub const TAGLINE: &str = "Fast, resumable Telegram media transfers";
const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// Frames of the laser reveal; about 400 ms at [`FRAME`].
const FRAMES: u16 = 14;
const FRAME: Duration = Duration::from_millis(28);

pub fn run(args: VersionArgs, output: OutputConfig) -> Result<(), CliError> {
    let info = VersionInfo {
        name: "tdln",
        version: env!("CARGO_PKG_VERSION"),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        repository: "https://github.com/beautifulrem/tdl-next",
    };

    if output.json {
        return write_stdout_json_pretty(&info);
    }
    if output.jsonl {
        return write_stdout_jsonl_item(&info);
    }

    let paint = Paint::stdout(&output);
    let cols = terminal_size::terminal_size_of(io::stdout()).map_or(80, |(w, _)| w.0);
    if paint.color
        && let Some(banner) = Banner::new(cols.min(80), LABEL, VERSION, TAGLINE)
    {
        draw_banner(&banner, &paint, !args.no_animation)?;
    }
    let text = format!(
        "Version: {}\nOS/Arch: {}/{}\nRepository: {}\n",
        info.version, info.os, info.arch, info.repository
    );
    write_stdout_str(&paint.fields(&text))
}

/// Prints the banner, sweeping a laser across it first when `animate` is set. The last
/// frame is the static banner, so an interrupted or skipped reveal leaves the same result.
fn draw_banner(banner: &Banner, paint: &Paint, animate: bool) -> Result<(), CliError> {
    let mut out = io::stdout().lock();
    let height = banner.height;
    let frames = if animate { FRAMES } else { 0 };
    for frame in 0..=frames {
        let laser = (frame < frames).then(|| {
            let t = f32::from(frame) / f32::from(FRAMES - 1);
            (t * f32::from(banner.width + 2)) as i32 - 1
        });
        let mut text = String::new();
        if frame > 0 {
            text.push_str(&format!("\x1b[{height}A\r"));
        }
        for y in 0..height {
            text.push_str("\x1b[2K");
            text.push_str(&banner_row(banner, paint, y, laser));
            text.push('\n');
        }
        out.write_all(text.as_bytes())
            .and_then(|()| out.flush())
            .map_err(CliError::Io)?;
        if frame < frames {
            std::thread::sleep(FRAME);
        }
    }
    Ok(())
}

/// One banner row, revealed up to the `laser` column when one is sweeping.
fn banner_row(banner: &Banner, paint: &Paint, y: u16, laser: Option<i32>) -> String {
    let (w0, w1) = banner.word;
    let word_w = f32::from(w1.saturating_sub(w0).max(1));
    let mut row = vec![(' ', String::new()); usize::from(banner.width)];
    for cell in banner.cells.iter().filter(|c| c.y == y) {
        let x = i32::from(cell.x);
        if laser.is_some_and(|l| x > l) {
            continue;
        }
        // Letters span the whole gradient; the hatching runs it across the banner.
        let t = match cell.ink {
            Part::Hatch => banner.hue(cell.x),
            _ => (f32::from(cell.x.saturating_sub(w0)) / word_w).min(1.0),
        };
        let hue = paint.sgr(Ink::grad(t)).unwrap_or_default();
        let dim = paint.sgr(Ink::Dim).unwrap_or_default();
        let bold = paint.sgr(Ink::Bold).unwrap_or_default();
        let glowing = laser.is_some_and(|l| l - x < 3);
        let style = match cell.ink {
            Part::Hatch | Part::Shadow => format!("{dim}{hue}"),
            Part::Word if glowing => format!("{bold}{hue}"),
            Part::Word => hue,
            Part::Label | Part::Version => format!("{bold}{hue}"),
            Part::Subtitle => dim,
        };
        row[usize::from(cell.x)] = (cell.ch, style);
    }
    // The beam: a bright bar through the word rows at the laser's column.
    if let Some(l) = laser
        && (1..5).contains(&y)
        && let Ok(x) = usize::try_from(l)
        && x < row.len()
    {
        let t = (l as f32 - f32::from(w0)) / word_w;
        row[x] = (
            '┃',
            paint.sgr(Ink::Bold).unwrap_or_default() + &paint.sgr(Ink::grad(t)).unwrap_or_default(),
        );
    }
    let mut text = String::new();
    for (ch, style) in row {
        if style.is_empty() {
            text.push(ch);
        } else {
            text.push_str(&style);
            text.push(ch);
            text.push_str("\x1b[0m");
        }
    }
    text.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip(s: &str) -> String {
        let mut out = String::new();
        let mut esc = false;
        for c in s.chars() {
            match (esc, c) {
                (false, '\x1b') => esc = true,
                (true, 'm') => esc = false,
                (true, _) => {}
                (false, c) => out.push(c),
            }
        }
        out
    }

    #[test]
    fn last_frame_is_the_static_banner_and_stays_in_bounds() {
        let banner = Banner::new(80, LABEL, VERSION, TAGLINE).expect("fits");
        let paint = Paint {
            color: true,
            truecolor: true,
        };
        for y in 0..banner.height {
            let row = banner_row(&banner, &paint, y, None);
            assert!(!row.contains('┃'), "no beam once settled");
            assert!(!row.contains("\x1b[4"), "no backgrounds");
            let plain = tdl_core::text::display_width(&strip(&row));
            assert!(plain <= 80, "row {y} is {plain} wide");
        }
        let mid = banner_row(&banner, &paint, 2, Some(20));
        assert!(mid.contains('┃'));
    }
}
