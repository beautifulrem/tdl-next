use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use tdl_core::{TransferKind, format_binary_bytes};
use tdl_storage::TransferHistoryEntry;

use crate::state::TuiApp;
use crate::text::{format_duration_secs, sanitize_single_line, truncate_to_width};
use crate::ui::kit::{self, Align, ListRender};

fn entry_name(item: &TransferHistoryEntry) -> String {
    item.destination
        .as_ref()
        .map(|p| {
            p.file_name().map_or_else(
                || sanitize_single_line(&p.display().to_string()),
                |s| sanitize_single_line(&s.to_string_lossy()),
            )
        })
        .unwrap_or_else(|| format!("task-{}", &item.task_id.to_string()[..8]))
}

fn duration(item: &TransferHistoryEntry) -> String {
    format_duration_secs(u64::try_from(item.duration_ms.max(0)).unwrap_or(0) / 1000)
}

const fn direction(kind: TransferKind) -> &'static str {
    match kind {
        TransferKind::Download => "↓",
        TransferKind::Upload => "↑",
        TransferKind::Forward => "→",
    }
}

pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect, _compact_title: bool) {
    let (rows, offset) = draw(frame, app, area);
    app.hitboxes.primary_list_area = rows;
    app.hitboxes.primary_list_offset = offset;
}

/// Draws the view and returns the clickable rows area with its first visible index.
fn draw(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) -> (Option<Rect>, usize) {
    let entries = app.filtered_history();
    let (list_area, detail_area) =
        kit::split_detail(area, app.show_transfer_detail && !entries.is_empty(), 5);

    let theme = &app.theme;
    let block = kit::panel(theme, "History", Some(entries.len()), true, list_area.width);
    let inner = block.inner(list_area);
    frame.render_widget(block, list_area);
    if inner.height == 0 || inner.width == 0 {
        return (None, 0);
    }

    if entries.is_empty() {
        let hint = Line::styled(
            "Completed, failed and canceled transfers land here.",
            theme.muted,
        )
        .centered();
        kit::empty_state(
            frame,
            inner,
            &app.fx,
            theme,
            "No finished transfers yet.",
            hint,
        );
        return (Some(inner), 0);
    }

    let w = usize::from(inner.width);
    let wide = w >= 50;
    let fixed: &[usize] = if wide { &[1, 1, 9, 6] } else { &[1, 1] };
    let name_w = kit::flex_width(w, fixed);
    let header = {
        let mut cells = vec![
            (String::new(), 1, Align::Left, theme.muted),
            (String::new(), 1, Align::Left, theme.muted),
            ("Name".to_string(), name_w, Align::Left, theme.muted),
        ];
        if wide {
            cells.push(("Size".to_string(), 9, Align::Right, theme.muted));
            cells.push(("Took".to_string(), 6, Align::Right, theme.muted));
        }
        kit::row(cells)
    };

    let (rows_area, start) = ListRender {
        header: Some(header),
        total: entries.len(),
        selected: app.history_selected,
        highlight: Some(theme.selection),
        theme,
        row: |idx: usize, _width: usize| {
            let item = entries[idx];
            let mut cells = vec![
                (
                    direction(item.kind).to_string(),
                    1,
                    Align::Left,
                    theme.muted,
                ),
                (entry_name(item), name_w, Align::Left, theme.base),
            ];
            if wide {
                cells.push((
                    format_binary_bytes(item.total_bytes),
                    9,
                    Align::Right,
                    theme.muted,
                ));
                cells.push((duration(item), 6, Align::Right, theme.muted));
            }
            let mut spans = vec![
                kit::state_glyph(theme, item.final_state, 0),
                Span::raw("  "),
            ];
            spans.extend(kit::row(cells).spans);
            Line::from(spans)
        },
    }
    .render(frame, inner);
    let hit = (Some(rows_area), start);

    let (Some(d_area), Some(item)) = (detail_area, entries.get(app.history_selected)) else {
        return hit;
    };
    let block = kit::panel(theme, "Details", None, false, d_area.width);
    let d_inner = block.inner(d_area);
    frame.render_widget(block, d_area);
    kit::outline(frame.buffer_mut(), list_area, theme);
    let dw = usize::from(d_inner.width);
    let last = item.error_summary.as_ref().map_or_else(
        || {
            let dest = item.destination.as_ref().map_or_else(
                || "–".to_string(),
                |p| sanitize_single_line(&p.display().to_string()),
            );
            kit::fields(theme, &[("Saved to", dest)], dw)
        },
        |err| {
            Line::styled(
                truncate_to_width(&format!("✗ {}", sanitize_single_line(err)), dw),
                theme.err,
            )
        },
    );
    let lines = vec![
        Line::styled(truncate_to_width(&entry_name(item), dw), theme.title),
        kit::fields(
            theme,
            &[
                ("Result", kit::state_label(item.final_state).to_string()),
                ("Direction", item.kind.to_string()),
                ("Size", format_binary_bytes(item.total_bytes)),
                ("Took", duration(item)),
            ],
            dw,
        ),
        last,
    ];
    frame.render_widget(Paragraph::new(lines), d_inner);
    hit
}
