//! Shared building blocks so every view speaks the same visual language.

use std::path::Path;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Rect, Spacing};
use ratatui::style::{Modifier, Style};
use ratatui::symbols::merge::MergeStrategy;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph};
use tdl_core::TransferState;
use tdl_core::brand;

use crate::fx::Fx;
use crate::text::{display_width, sanitize_single_line, truncate_to_width};
use crate::theme::TuiTheme;
use crate::ui::{centered_rect, visible_window};

/// Gap between table columns.
pub(crate) const GAP: usize = 2;

/// Rounded panel whose border shows focus: every border carries the accent (the brand
/// gradient on truecolor), dimmed unless focused, so joined panels read as one lit frame.
/// The title is the name plus a dim count, and content sits a column in from either side.
/// Panels laid out with [`JOIN`] share one edge, joined with tees where they meet.
pub(crate) fn panel<'a>(
    theme: &TuiTheme,
    title: &str,
    count: Option<usize>,
    focused: bool,
    outer_width: u16,
) -> Block<'a> {
    let budget = usize::from(outer_width.saturating_sub(4));
    let count = count.map(|n| format!("{n} ")).unwrap_or_default();
    let count = if display_width(&count) + 4 <= budget {
        count
    } else {
        String::new()
    };
    let name = truncate_to_width(
        &format!(" {title} "),
        budget.saturating_sub(display_width(&count)),
    );
    Block::bordered()
        .border_type(BorderType::Rounded)
        .merge_borders(MergeStrategy::Fuzzy)
        .padding(Padding::horizontal(1))
        .border_style(if focused {
            focus(theme)
        } else {
            theme.accent.add_modifier(Modifier::DIM)
        })
        .title(Line::from(vec![
            Span::styled(name, theme.title),
            Span::styled(count, theme.muted),
        ]))
}

/// Layout spacing for neighboring panels: they overlap by one cell so their borders merge.
pub(crate) const JOIN: Spacing = Spacing::Overlap(1);

/// Repaints the box-drawing cells on `area`'s edge with `style`, so a focused panel keeps
/// its whole outline where a neighbor drawn after it shares an edge. Titles are untouched.
pub(crate) fn outline(buf: &mut Buffer, area: Rect, theme: &TuiTheme) {
    let style = focus(theme);
    let area = area.intersection(buf.area);
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let edge = y == area.top()
                || y + 1 == area.bottom()
                || x == area.left()
                || x + 1 == area.right();
            let cell = &mut buf[(x, y)];
            let boxed = cell
                .symbol()
                .chars()
                .next()
                .is_some_and(|c| ('\u{2500}'..='\u{257F}').contains(&c));
            if edge && boxed {
                cell.set_style(style);
            }
        }
    }
}

/// Focused border style; it clears the dim a neighbor's border leaves on a shared edge.
fn focus(theme: &TuiTheme) -> Style {
    theme.accent.remove_modifier(Modifier::DIM)
}

/// Splits off a bottom detail pane of `height` rows when there is room for both.
pub(crate) fn split_detail(area: Rect, want: bool, height: u16) -> (Rect, Option<Rect>) {
    if want && area.width >= 60 && area.height >= 12 {
        let [list, detail] = Layout::vertical([Constraint::Min(5), Constraint::Length(height)])
            .spacing(JOIN)
            .areas(area);
        (list, Some(detail))
    } else {
        (area, None)
    }
}

/// Reserve the same detail pane in Transfers, Queue and History.
pub(super) fn transfer_panel(
    frame: &mut Frame<'_>,
    app: &crate::TuiApp,
    area: Rect,
    count: usize,
) -> (Option<Rect>, Option<Rect>) {
    let (list, detail) = split_detail(area, app.transfers.show_detail && count > 0, 5);
    let inner = render_panel(
        frame,
        &app.theme,
        list,
        app.active_view.title(),
        Some(count),
        true,
    );
    (inner, detail)
}

/// Renders a standard bordered panel and returns its non-empty inner area.
pub(crate) fn render_panel(
    frame: &mut Frame<'_>,
    theme: &TuiTheme,
    area: Rect,
    title: &str,
    count: Option<usize>,
    focused: bool,
) -> Option<Rect> {
    let block = panel(theme, title, count, focused, area.width);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    (inner.height > 0 && inner.width > 0).then_some(inner)
}

/// Renders the shared `"Details"` panel in `d_area`, passing its inner width to `build_lines`.
pub(crate) fn render_detail_panel(
    frame: &mut Frame<'_>,
    theme: &TuiTheme,
    d_area: Rect,
    build_lines: impl FnOnce(usize) -> Vec<Line<'static>>,
) {
    if let Some(d_inner) = render_panel(frame, theme, d_area, "Details", None, true) {
        let lines = build_lines(usize::from(d_inner.width));
        frame.render_widget(Paragraph::new(lines), d_inner);
    }
}

/// Column alignment inside a table row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Align {
    Left,
    Right,
}

/// Lays out cells at fixed widths separated by [`GAP`]; cells with width `0` are omitted.
pub(crate) fn row(cells: &[(&str, usize, Align, Style)]) -> Line<'static> {
    let mut spans = Vec::with_capacity(cells.len() * 2);
    for &(text, width, align, style) in cells {
        if width == 0 {
            continue;
        }
        if !spans.is_empty() {
            spans.push(Span::raw(" ".repeat(GAP)));
        }
        let fitted = truncate_to_width(text, width);
        let pad = " ".repeat(width.saturating_sub(display_width(&fitted)));
        let text = match align {
            Align::Left => format!("{fitted}{pad}"),
            Align::Right => format!("{pad}{fitted}"),
        };
        spans.push(Span::styled(text, style));
    }
    Line::from(spans)
}

/// Prefix a table row with its single-cell state indicator.
pub(super) fn state_row(
    glyph: Span<'static>,
    cells: &[(&str, usize, Align, Style)],
) -> Line<'static> {
    let mut spans = vec![glyph, Span::raw(" ".repeat(GAP))];
    spans.extend(row(cells).spans);
    Line::from(spans)
}

/// Dim table header row laid out with the same widths and alignments as [`row`].
pub(crate) fn header(theme: &TuiTheme, cols: &[(&str, usize, Align)]) -> Line<'static> {
    let cells: Vec<_> = cols
        .iter()
        .map(|&(label, width, align)| (label, width, align, theme.muted))
        .collect();
    row(&cells)
}

/// Width left for the flexible column once `fixed` columns and their gaps are placed.
pub(crate) fn flex_width(total: usize, fixed: &[usize]) -> usize {
    let used: usize = fixed.iter().sum::<usize>() + GAP * fixed.len();
    total.saturating_sub(used)
}

/// Tables share a dim header when there is room for at least two rows.
pub(super) fn render_table<T>(
    frame: &mut Frame<'_>,
    mut area: Rect,
    theme: &TuiTheme,
    header: Line<'static>,
    selected: usize,
    rows: impl ExactSizeIterator<Item = T>,
    format_row: impl FnMut(T) -> Line<'static>,
) -> (Rect, usize) {
    if area.height >= 3 {
        let head = Rect { height: 1, ..area };
        frame.render_widget(Paragraph::new(header).style(theme.muted), head);
        area.y += 1;
        area.height -= 1;
    }
    render_list(
        frame,
        area,
        selected,
        0,
        Some(theme.selection),
        rows,
        format_row,
    )
}

/// Keep the preferred first row while the selection fits. Return the visible
/// area and its first index for mouse hit-testing.
pub(super) fn render_list<T>(
    frame: &mut Frame<'_>,
    area: Rect,
    selected: usize,
    first: usize,
    highlight: Option<Style>,
    rows: impl ExactSizeIterator<Item = T>,
    format_row: impl FnMut(T) -> Line<'static>,
) -> (Rect, usize) {
    let height = usize::from(area.height);
    let total = rows.len();
    let (minimum, _) = visible_window(selected, total, height);
    let start = first
        .min(selected)
        .min(total.saturating_sub(height))
        .max(minimum);
    for (offset, line) in rows.skip(start).take(height).map(format_row).enumerate() {
        let rect = Rect {
            y: area.y + offset as u16,
            height: 1,
            ..area
        };
        frame.render_widget(Paragraph::new(line), rect);
        if let Some(style) = highlight
            && start + offset == selected
        {
            frame.buffer_mut().set_style(rect, style);
        }
    }
    (area, start)
}

/// Thick progress line with half-cell resolution: `━━━━╸────`. On truecolor terminals the
/// fill runs along the brand gradient lifted toward white, so it glows apart from the
/// borders that share its hues; elsewhere it is bold.
pub(crate) fn bar(theme: &TuiTheme, ratio: f64, width: usize) -> Vec<Span<'static>> {
    let (full, half, rest) = brand::bar_cells(ratio, width);
    let mut spans = Vec::with_capacity(full + 2);
    let filled = (0..full)
        .map(|_| brand::BAR_FULL)
        .chain(half.then_some(brand::BAR_HALF));
    if theme.uses_truecolor() {
        let span = width.saturating_sub(1).max(1) as f32;
        spans.extend(
            filled
                .enumerate()
                .map(|(i, g)| Span::styled(g, theme.glow(i as f32 / span, 1.35))),
        );
    } else {
        let style = theme.accent.add_modifier(Modifier::BOLD);
        spans.push(Span::styled(filled.collect::<String>(), style));
    }
    spans.push(Span::styled(brand::BAR_EMPTY.repeat(rest), theme.muted));
    spans
}

/// Percentage of `done` over `total`, `0` when the total is unknown.
pub(crate) fn ratio(done: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (done as f64 / total as f64).clamp(0.0, 1.0)
    }
}

/// One-cell state glyph; running tasks animate with the tick counter.
pub(crate) fn state_glyph(theme: &TuiTheme, state: TransferState, ticks: u64) -> Span<'static> {
    let style = match brand::state_tone(state) {
        brand::StateTone::Active => theme.accent,
        brand::StateTone::Warn => theme.warn,
        brand::StateTone::Error => theme.err,
        brand::StateTone::Ok => theme.ok,
        brand::StateTone::Muted => theme.muted,
    };
    Span::styled(brand::state_glyph(state, ticks), style)
}

pub(crate) use brand::state_label;

/// `key label  key label` hints; pairs that do not fit in `width` are dropped from the end.
pub(crate) fn key_hints(theme: &TuiTheme, pairs: &[(&str, &str)], width: usize) -> Line<'static> {
    let mut spans = Vec::new();
    let mut used = 0;
    for (key, label) in pairs {
        let sep = if spans.is_empty() { 0 } else { 3 };
        let w = sep + display_width(key) + 1 + display_width(label);
        if used + w > width {
            break;
        }
        if sep > 0 {
            spans.push(Span::raw("   "));
        }
        spans.push(Span::styled((*key).to_string(), theme.key));
        spans.push(Span::styled(format!(" {label}"), theme.muted));
        used += w;
    }
    Line::from(spans)
}

/// Dim `label` followed by its value; pairs are separated by wide gaps.
pub(crate) fn fields(theme: &TuiTheme, pairs: &[(&str, String)], width: usize) -> Line<'static> {
    let mut spans = Vec::new();
    let mut used = 0;
    for (label, value) in pairs {
        let sep = if spans.is_empty() { 0 } else { 3 };
        let room = width.saturating_sub(used + sep + display_width(label) + 1);
        if room == 0 {
            break;
        }
        let value = truncate_to_width(value, room);
        if sep > 0 {
            spans.push(Span::raw("   "));
        }
        used += sep + display_width(label) + 1 + display_width(&value);
        spans.push(Span::styled(format!("{label} "), theme.muted));
        spans.push(Span::styled(value, theme.base));
    }
    Line::from(spans)
}

/// A detail pane's last line: the error in red when there is one, else where the file goes.
pub(crate) fn outcome_line(
    theme: &TuiTheme,
    error: Option<&str>,
    dest_label: &str,
    dest: Option<&Path>,
    width: usize,
) -> Line<'static> {
    if let Some(err) = error {
        let text = truncate_to_width(&format!("✗ {}", sanitize_single_line(err)), width);
        return Line::styled(text, theme.err);
    }
    let dest = dest.map_or_else(
        || "–".to_string(),
        |p| sanitize_single_line(&p.display().to_string()),
    );
    fields(theme, &[(dest_label, dest)], width)
}

/// Centered empty state: a plain headline and a dim hint that teaches the next step.
pub(crate) fn empty_state(
    frame: &mut Frame<'_>,
    inner: Rect,
    fx: &Fx,
    theme: &TuiTheme,
    headline: &str,
    hint: Line<'static>,
) {
    let width = usize::from(inner.width);
    let top = usize::from(inner.height.saturating_sub(2) / 3);
    // Plasma backdrop around, never under, the message rows.
    let first = inner.y + top as u16;
    fx.plasma(
        frame.buffer_mut(),
        theme,
        inner,
        (first.saturating_sub(1), first + 2),
    );
    let mut lines = vec![Line::raw(""); top];
    lines.push(Line::styled(truncate_to_width(headline, width), theme.base));
    lines.push(hint);
    frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center), inner);
}

/// Centered three-line empty state with a secondary detail line (such as an error message)
/// between the headline and recovery hint. On short panels (`inner.height < 3`), drops blank
/// padding and the detail line so the headline and recovery hint stay visible.
pub(crate) fn empty_state_with_detail(
    frame: &mut Frame<'_>,
    inner: Rect,
    fx: &Fx,
    theme: &TuiTheme,
    headline: &str,
    detail: Line<'static>,
    hint: Line<'static>,
) {
    if inner.height < 3 {
        empty_state(frame, inner, fx, theme, headline, hint);
        return;
    }
    let width = usize::from(inner.width);
    let top = usize::from(inner.height.saturating_sub(3) / 3);
    let first = inner.y + top as u16;
    fx.plasma(
        frame.buffer_mut(),
        theme,
        inner,
        (first.saturating_sub(1), first + 3),
    );
    let mut lines = vec![Line::raw(""); top];
    lines.push(Line::styled(truncate_to_width(headline, width), theme.base));
    lines.push(detail);
    lines.push(hint);
    frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center), inner);
}

/// Centered empty state for a filtered list: shows `headline` and a key hint to clear the
/// filter (or focus the pane first).
pub(crate) fn filtered_empty_state(
    frame: &mut Frame<'_>,
    inner: Rect,
    fx: &Fx,
    theme: &TuiTheme,
    headline: &str,
    hint_pair: (&str, &str),
) {
    let hint = key_hints(theme, &[hint_pair], usize::from(inner.width)).centered();
    empty_state(frame, inner, fx, theme, headline, hint);
}

/// Renders a centered modal panel, dropping empty spacer lines first on short terminals so
/// errors and key hints stay visible.
pub(crate) fn render_modal(
    frame: &mut Frame<'_>,
    theme: &TuiTheme,
    area: Rect,
    modal_w: u16,
    title: &str,
    right_title: &str,
    mut lines: Vec<Line<'static>>,
) {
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
    let block = panel(theme, title, None, true, modal.width)
        .title(Line::styled(format!(" {right_title} "), theme.muted).right_aligned());
    frame.render_widget(Paragraph::new(lines).block(block), modal);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TuiColorMode;

    #[test]
    fn scrolled_table_formats_only_visible_rows_and_highlights_the_selected_one() {
        let theme = TuiTheme::from_mode(TuiColorMode::Mono);
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(8, 4)).expect("terminal");
        let mut formatted = Vec::new();
        term.draw(|frame| {
            let area = frame.area();
            let hit = render_table(
                frame,
                area,
                &theme,
                "Name".into(),
                9999,
                0..10_000usize,
                |index| {
                    formatted.push(index);
                    Line::from(index.to_string())
                },
            );
            assert_eq!(hit, (Rect::new(0, 1, 8, 3), 9997));
        })
        .expect("draw");
        assert_eq!(formatted, [9997, 9998, 9999]);
        let buffer = term.backend().buffer();
        assert!(!buffer[(7, 2)].modifier.contains(Modifier::REVERSED));
        assert!(buffer[(7, 3)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn glyphs_are_single_cell_text_presentation() {
        for glyph in brand::SPINNER
            .iter()
            .chain(["↓", "↑", "→", "●", "›", "▏", "·"].iter())
        {
            assert_eq!(display_width(glyph), 1, "{glyph:?} must occupy one cell");
            assert!(
                !glyph.contains('\u{FE0F}'),
                "{glyph:?} must not request emoji presentation"
            );
        }
    }

    #[test]
    fn neighboring_panels_share_one_joined_edge() {
        use ratatui::widgets::Widget;
        let theme = TuiTheme::from_mode(TuiColorMode::Color);
        let area = Rect::new(0, 0, 60, 12);
        let mut buf = Buffer::empty(area);
        let (list, detail) = split_detail(area, true, 5);
        let detail = detail.expect("room for both");
        panel(&theme, "List", None, true, list.width).render(list, &mut buf);
        panel(&theme, "Details", None, false, detail.width).render(detail, &mut buf);
        outline(&mut buf, list, &theme);
        let y = detail.y;
        assert_eq!(y + 1, list.bottom());
        assert_eq!(buf[(0, y)].symbol(), "├");
        assert_eq!(buf[(59, y)].symbol(), "┤");
        assert_eq!(buf[(0, 0)].symbol(), "╭");
        assert_eq!(buf[(10, y)].fg, ratatui::style::Color::Cyan);
        assert!(!buf[(10, y)].modifier.contains(Modifier::DIM));
        let bottom = detail.bottom() - 1;
        assert_eq!(
            buf[(10, bottom)].fg,
            ratatui::style::Color::Cyan,
            "unfocused edges keep the accent"
        );
        assert!(
            buf[(10, bottom)].modifier.contains(Modifier::DIM),
            "but dimmed"
        );
        assert!(
            buf[(2, y)].modifier.contains(Modifier::BOLD),
            "the Details title stays"
        );
        assert_eq!(buf[(2, y)].symbol(), "D");
    }

    #[test]
    fn bar_fills_half_cells_and_keeps_its_width() {
        let theme = TuiTheme::from_mode(TuiColorMode::Mono);
        let text = |r: f64| {
            bar(&theme, r, 10)
                .iter()
                .map(|s| s.content.to_string())
                .collect::<String>()
        };
        assert_eq!(text(0.0), "──────────");
        assert_eq!(text(0.25), "━━╸───────");
        assert_eq!(text(1.0), "━━━━━━━━━━");
        for step in 0..=20 {
            assert_eq!(display_width(&text(f64::from(step) / 20.0)), 10);
        }
    }

    #[test]
    fn rows_and_hints_never_exceed_their_width() {
        let theme = TuiTheme::from_mode(TuiColorMode::Color);
        let line = row(&[
            ("中文文件_テスト.mp4", 7, Align::Left, theme.base),
            ("1.50 GB", 5, Align::Right, theme.muted),
        ]);
        assert_eq!(line.width(), 7 + GAP + 5);
        let leading_zero = row(&[
            ("hidden", 0, Align::Left, theme.base),
            ("Queued", 6, Align::Right, theme.muted),
        ]);
        assert_eq!(leading_zero.to_string(), "Queued");
        let hints = key_hints(
            &theme,
            &[("p", "pause"), ("r", "resume"), ("x", "cancel")],
            20,
        );
        assert!(hints.width() <= 20);
        assert_eq!(hints.to_string(), "p pause   r resume");
    }
}
