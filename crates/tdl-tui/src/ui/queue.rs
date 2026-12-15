use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use tdl_core::text::percent;
use tdl_core::{TransferState, format_binary_bytes};

use crate::state::{TuiApp, task_name};
use crate::text::truncate_to_width;
use crate::ui::kit::{self, Align, ListRender};

/// Draws the view and returns the clickable rows area with its first visible index.
pub(super) fn draw(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) -> (Option<Rect>, usize) {
    let tasks = app.filtered_queue_tasks();
    let (list_area, detail_area) =
        kit::split_detail(area, app.transfers.show_detail && !tasks.is_empty(), 5);

    let theme = &app.theme;
    let Some(inner) = kit::render_panel(frame, theme, list_area, "Queue", Some(tasks.len()), true)
    else {
        return (None, 0);
    };

    if tasks.is_empty() {
        let hint = kit::key_hints(
            theme,
            &[("4", "pick media to download")],
            usize::from(inner.width),
        )
        .centered();
        kit::empty_state(frame, inner, &app.fx, theme, "No unfinished tasks.", hint);
        return (Some(inner), 0);
    }

    let w = usize::from(inner.width);
    let wide = w >= 56;
    let fixed: &[usize] = if wide { &[1, 12, 4, 9] } else { &[1, 12] };
    let name_w = kit::flex_width(w, fixed);
    let header = kit::header(
        theme,
        &[
            ("", 1, Align::Left),
            ("Name", name_w, Align::Left),
            ("State", 12, Align::Left),
            ("Done", if wide { 4 } else { 0 }, Align::Right),
            ("Size", if wide { 9 } else { 0 }, Align::Right),
        ],
    );

    let ticks = app.ticks;
    let (rows_area, start) = ListRender {
        header: Some(header),
        total: tasks.len(),
        selected: app.transfers.queue_selected,
        highlight: Some(theme.selection),
        theme,
        row: |idx: usize| {
            let task = tasks[idx];
            let state_style = match task.state {
                TransferState::Failed => theme.err,
                TransferState::Paused | TransferState::WaitingRateLimit => theme.warn,
                _ => theme.muted,
            };
            let (done, total) = app.task_progress(task);
            let name = task_name(task);
            let pct = wide.then(|| {
                format!(
                    "{}%",
                    percent(done, total, task.state == TransferState::Completed)
                )
            });
            let size = wide.then(|| format_binary_bytes(total));
            let mut spans = vec![kit::state_glyph(theme, task.state, ticks), Span::raw("  ")];
            spans.extend(
                kit::row(&[
                    (&name, name_w, Align::Left, theme.base),
                    (kit::state_label(task.state), 12, Align::Left, state_style),
                    (
                        pct.as_deref().unwrap_or(""),
                        if wide { 4 } else { 0 },
                        Align::Right,
                        theme.base,
                    ),
                    (
                        size.as_deref().unwrap_or(""),
                        if wide { 9 } else { 0 },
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

    if let (Some(d_area), Some(task)) = (detail_area, tasks.get(app.transfers.queue_selected)) {
        kit::render_detail_panel(frame, theme, d_area, |dw| {
            let (done, total) = app.task_progress(task);
            let mut stats = vec![
                ("State", kit::state_label(task.state).to_string()),
                (
                    "Done",
                    format!(
                        "{} of {}",
                        format_binary_bytes(done),
                        format_binary_bytes(total)
                    ),
                ),
            ];
            if task.attempt > 0 {
                stats.push(("Attempts", task.attempt.to_string()));
            }
            let last = kit::outcome_line(
                theme,
                task.last_error.as_deref(),
                "Saving to",
                task.destination.as_deref(),
                dw,
            );
            vec![
                Line::styled(truncate_to_width(&task_name(task), dw), theme.title),
                kit::fields(theme, &stats, dw),
                last,
            ]
        });
    }
    hit
}
