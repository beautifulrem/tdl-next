//! The release notice: a one-row banner above the footer and the `Update tdln` dialog.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

use super::{centered_rect, kit};
use crate::state::{TuiApp, UpdatePhase, UpdateState};
use crate::text::{display_width, sanitize_single_line, truncate_to_width, wrap_to_width};
use crate::theme::TuiTheme;

/// Dialog width when the terminal allows it; a long update command widens it further.
const DIALOG_WIDTH: u16 = 64;

/// The banner on screen, if any: an offered update the user has not put away.
pub(super) fn banner_state(app: &TuiApp) -> Option<&UpdateState> {
    app.update.as_ref().filter(|u| !u.dismissed)
}

/// One row: what happened on the left, its keys on the right.
pub(super) fn render_banner(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let Some(update) = banner_state(app) else {
        return;
    };
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }
    let theme = &app.theme;
    let offer = &update.offer;
    let headline = theme.accent.add_modifier(Modifier::BOLD);
    let (glyph, glyph_style, head, head_style, tail, keys): (
        String,
        Style,
        String,
        Style,
        String,
        &[(&str, &str)],
    ) = match &update.phase {
        UpdatePhase::Offered => (
            "↑ ".to_string(),
            theme.accent,
            format!("tdln {} is available", offer.latest),
            headline,
            format!(" · you have {}", offer.current),
            &[("u", "update"), ("U", "dismiss")],
        ),
        UpdatePhase::Installing => (
            format!("{} ", tdl_core::brand::spinner(app.ticks)),
            theme.accent,
            format!("Installing tdln {}…", offer.latest),
            theme.base,
            String::new(),
            &[("u", "details")],
        ),
        UpdatePhase::Installed => (
            "✓ ".to_string(),
            theme.ok,
            format!("tdln {} installed", offer.latest),
            theme.title,
            " · restart tdln to use it".to_string(),
            &[("q", "quit"), ("U", "dismiss")],
        ),
        UpdatePhase::Failed(_) => (
            "✗ ".to_string(),
            theme.err,
            format!("Couldn't install tdln {}", offer.latest),
            theme.err,
            String::new(),
            &[("u", "details"), ("U", "dismiss")],
        ),
    };
    let hints = kit::key_hints(theme, keys, width / 2);
    // Two columns keep the text off the keys; the version detail goes first when short.
    let budget = width.saturating_sub(hints.width() + 2);
    let head = truncate_to_width(&head, budget.saturating_sub(display_width(&glyph)));
    let room = budget.saturating_sub(display_width(&glyph) + display_width(&head));
    let mut spans = vec![
        Span::styled(glyph, glyph_style),
        Span::styled(head, head_style),
    ];
    if !tail.is_empty() && display_width(&tail) <= room {
        spans.push(Span::styled(tail, theme.muted));
    }
    let used: usize = spans.iter().map(|s| display_width(&s.content)).sum();
    spans.push(Span::raw(
        " ".repeat(width.saturating_sub(used + hints.width())),
    ));
    spans.extend(hints.spans);
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The `Update tdln` dialog: the release, then what can be done about it in this phase.
pub(super) fn render_dialog(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let Some(update) = app.update.as_ref() else {
        return;
    };
    let theme = &app.theme;
    let offer = &update.offer;
    // Room for the update command on one line, so it copies whole when the terminal allows.
    let want = offer
        .command
        .as_deref()
        .map_or(0, |cmd| display_width(cmd) + 4);
    // A few columns of margin keep a wide dialog from fusing with the panels behind it.
    let fit = u16::try_from(want)
        .unwrap_or(u16::MAX)
        .min(area.width.saturating_sub(6));
    let modal_w = fit.max(DIALOG_WIDTH).min(area.width);
    // Border plus one column of padding on each side.
    let w = usize::from(modal_w.saturating_sub(4)).max(1);
    let words = |s: &str, style: Style| -> Vec<Line<'static>> {
        word_wrap(s, w)
            .into_iter()
            .map(|line| Line::styled(line, style))
            .collect()
    };

    let mut lines: Vec<Line<'static>> = Vec::new();
    match &update.phase {
        UpdatePhase::Offered => {
            lines.push(headline(
                theme,
                &format!("tdln {} is available", offer.latest),
                &format!(" · you have {}", offer.current),
                w,
            ));
            lines.push(Line::default());
            if let Some(cmd) = &offer.command {
                lines.extend(words("Update it the way it was installed:", theme.base));
                lines.extend(words(cmd, theme.key));
                lines.push(Line::default());
            }
            lines.push(Line::styled("Release notes", theme.muted));
            lines.extend(words(&offer.release_url, theme.accent));
        }
        UpdatePhase::Installing => {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{} ", tdl_core::brand::spinner(app.ticks)),
                    theme.accent,
                ),
                Span::styled(
                    truncate_to_width(
                        &format!("Downloading and verifying tdln {}…", offer.latest),
                        w.saturating_sub(2),
                    ),
                    theme.base,
                ),
            ]));
            lines.extend(words("Transfers keep running meanwhile.", theme.muted));
        }
        UpdatePhase::Installed => {
            lines.push(Line::from(vec![
                Span::styled("✓ ", theme.ok),
                Span::styled(
                    truncate_to_width(
                        &format!("Installed tdln {}", offer.latest),
                        w.saturating_sub(2),
                    ),
                    theme.title,
                ),
            ]));
            lines.extend(words(
                &format!(
                    "Restart tdln to use it. This session runs {} until you quit.",
                    offer.current
                ),
                theme.base,
            ));
        }
        UpdatePhase::Failed(message) => {
            lines.extend(words(
                &format!("✗ Couldn't install tdln {}", offer.latest),
                theme.err,
            ));
            lines.extend(words(message, theme.base));
        }
    }

    lines.push(Line::default());
    let skip = format!("skip {}", offer.latest);
    let hints: Vec<(&str, &str)> = match &update.phase {
        UpdatePhase::Offered if update.installs_itself() => {
            vec![("Enter", "update now"), ("s", &skip), ("Esc", "later")]
        }
        UpdatePhase::Offered => vec![("s", &skip), ("Esc", "close")],
        UpdatePhase::Installing => vec![("Esc", "hide")],
        UpdatePhase::Installed => vec![("q", "quit"), ("Esc", "close")],
        UpdatePhase::Failed(_) => vec![("Enter", "retry"), ("s", &skip), ("Esc", "close")],
    };
    lines.push(kit::key_hints(theme, &hints, w));

    // Short terminals drop the spacer rows first so the keys stay visible.
    let room = usize::from(area.height.saturating_sub(2));
    while lines.len() > room {
        let Some(pos) = lines.iter().position(|l| l.width() == 0) else {
            break;
        };
        lines.remove(pos);
    }

    let modal_h = u16::try_from(lines.len() + 2).unwrap_or(u16::MAX);
    let modal = centered_rect(area, modal_w, modal_h);
    frame.render_widget(Clear, modal);
    let block = kit::panel(theme, "Update tdln", None, true, modal.width).title(
        Line::styled(
            format!(" {} ", sanitize_single_line(&offer.installed_with)),
            theme.muted,
        )
        .right_aligned(),
    );
    frame.render_widget(Paragraph::new(lines).block(block), modal);
}

/// `head` in bold with a dim `tail` after it when both fit in `width`.
fn headline(theme: &TuiTheme, head: &str, tail: &str, width: usize) -> Line<'static> {
    let head = truncate_to_width(head, width);
    let mut spans = vec![Span::styled(head.clone(), theme.title)];
    if display_width(&head) + display_width(tail) <= width {
        spans.push(Span::styled(tail.to_string(), theme.muted));
    }
    Line::from(spans)
}

/// Breaks `s` between words into lines at most `width` wide; a word longer than a line is
/// split where it has to be.
fn word_wrap(s: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in sanitize_single_line(s).split(' ').filter(|w| !w.is_empty()) {
        let need = display_width(&cur) + usize::from(!cur.is_empty()) + display_width(word);
        if need <= width {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(word);
            continue;
        }
        if !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
        }
        if display_width(word) <= width {
            cur.push_str(word);
        } else {
            let mut pieces = wrap_to_width(word, width);
            cur = pieces.pop().unwrap_or_default();
            lines.extend(pieces);
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::word_wrap;

    #[test]
    fn word_wrap_breaks_between_words_and_splits_only_overlong_ones() {
        assert_eq!(
            word_wrap("Update it the way it was installed:", 16),
            ["Update it the", "way it was", "installed:"]
        );
        assert_eq!(word_wrap("abcdefghij xy", 4), ["abcd", "efgh", "ij", "xy"]);
        assert_eq!(word_wrap("", 10), [""]);
    }
}
