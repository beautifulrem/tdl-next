use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use tdl_core::{TransferKind, format_binary_bytes};
use tdl_storage::TransferHistoryEntry;

use crate::state::{TuiApp, task_label};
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
        .unwrap_or_else(|| task_label(item.task_id))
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

/// Draws the view and returns the clickable rows area with its first visible index.
pub(super) fn draw(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) -> (Option<Rect>, usize) {
    let entries = app.filtered_history();
    let (list_area, detail_area) =
        kit::split_detail(area, app.transfers.show_detail && !entries.is_empty(), 5);

    let theme = &app.theme;
    let Some(inner) = kit::render_panel(
        frame,
        theme,
        list_area,
        "History",
        Some(entries.len()),
        true,
    ) else {
        return (None, 0);
    };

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
    let header = kit::header(
        theme,
        &[
            ("", 1, Align::Left),
            ("", 1, Align::Left),
            ("Name", name_w, Align::Left),
            ("Size", if wide { 9 } else { 0 }, Align::Right),
            ("Took", if wide { 6 } else { 0 }, Align::Right),
        ],
    );

    let (rows_area, start) = ListRender {
        header: Some(header),
        total: entries.len(),
        selected: app.transfers.history_selected,
        highlight: Some(theme.selection),
        theme,
        row: |idx: usize| {
            let item = entries[idx];
            let name = entry_name(item);
            let size = wide.then(|| format_binary_bytes(item.total_bytes));
            let took = wide.then(|| duration(item));
            let mut spans = vec![
                kit::state_glyph(theme, item.final_state, 0),
                Span::raw("  "),
            ];
            spans.extend(
                kit::row(&[
                    (direction(item.kind), 1, Align::Left, theme.muted),
                    (&name, name_w, Align::Left, theme.base),
                    (
                        size.as_deref().unwrap_or(""),
                        if wide { 9 } else { 0 },
                        Align::Right,
                        theme.muted,
                    ),
                    (
                        took.as_deref().unwrap_or(""),
                        if wide { 6 } else { 0 },
                        Align::Right,
                        theme.muted,
                    ),
                ])
                .spans,
            );
            Line::from(spans)
        },
    }
    .render(frame, inner);
    let hit = (Some(rows_area), start);

    if let (Some(d_area), Some(item)) = (detail_area, entries.get(app.transfers.history_selected)) {
        kit::render_detail_panel(frame, theme, d_area, |dw| {
            let last = kit::outcome_line(
                theme,
                item.error_summary.as_deref(),
                "Saved to",
                item.destination.as_deref(),
                dw,
            );
            vec![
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
            ]
        });
    }
    hit
}
