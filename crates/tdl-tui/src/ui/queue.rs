use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use tdl_core::{TransferState, format_binary_bytes};

use crate::state::{TuiApp, task_name};
use crate::text::{sanitize_single_line, truncate_to_width};
use crate::ui::kit::{self, Align, ListRender};

pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect, _compact_title: bool) {
    let (rows, offset) = draw(frame, app, area);
    app.hitboxes.primary_list_area = rows;
    app.hitboxes.primary_list_offset = offset;
}

/// Draws the view and returns the clickable rows area with its first visible index.
fn draw(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) -> (Option<Rect>, usize) {
    let tasks = app.filtered_queue_tasks();
    let (list_area, detail_area) =
        kit::split_detail(area, app.show_transfer_detail && !tasks.is_empty(), 5);

    let theme = &app.theme;
    let block = kit::panel(theme, "Queue", Some(tasks.len()), true, list_area.width);
    let inner = block.inner(list_area);
    frame.render_widget(block, list_area);
    if inner.height == 0 || inner.width == 0 {
        return (None, 0);
    }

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
    let header = {
        let mut cells = vec![
            (String::new(), 1, Align::Left, theme.muted),
            ("Name".to_string(), name_w, Align::Left, theme.muted),
            ("State".to_string(), 12, Align::Left, theme.muted),
        ];
        if wide {
            cells.push(("Done".to_string(), 4, Align::Right, theme.muted));
            cells.push(("Size".to_string(), 9, Align::Right, theme.muted));
        }
        kit::row(cells)
    };

    let ticks = app.ticks;
    let (rows_area, start) = ListRender {
        header: Some(header),
        total: tasks.len(),
        selected: app.queue_selected,
        highlight: Some(theme.selection),
        theme,
        row: |idx: usize, _width: usize| {
            let task = tasks[idx];
            let state_style = match task.state {
                TransferState::Failed => theme.err,
                TransferState::Paused | TransferState::WaitingRateLimit => theme.warn,
                _ => theme.muted,
            };
            let (done, total) = app.task_progress(task);
            let ratio = kit::ratio(done, total);
            let mut cells = vec![
                (task_name(task), name_w, Align::Left, theme.base),
                (
                    kit::state_label(task.state).to_string(),
                    12,
                    Align::Left,
                    state_style,
                ),
            ];
            if wide {
                cells.push((
                    format!("{:.0}%", ratio * 100.0),
                    4,
                    Align::Right,
                    theme.base,
                ));
                cells.push((format_binary_bytes(total), 9, Align::Right, theme.muted));
            }
            let mut spans = vec![kit::state_glyph(theme, task.state, ticks), Span::raw("  ")];
            spans.extend(kit::row(cells).spans);
            Line::from(spans)
        },
    }
    .render(frame, inner);
    let hit = (Some(rows_area), start);

    let (Some(d_area), Some(task)) = (detail_area, tasks.get(app.queue_selected)) else {
        return hit;
    };
    let block = kit::panel(theme, "Details", None, false, d_area.width);
    let d_inner = block.inner(d_area);
    frame.render_widget(block, d_area);
    kit::outline(frame.buffer_mut(), list_area, theme);
    let dw = usize::from(d_inner.width);
    let mut stats = vec![
        ("State", kit::state_label(task.state).to_string()),
        ("Done", {
            let (done, total) = app.task_progress(task);
            format!(
                "{} of {}",
                format_binary_bytes(done),
                format_binary_bytes(total)
            )
        }),
    ];
    if task.attempt > 0 {
        stats.push(("Attempts", task.attempt.to_string()));
    }
    let last = task.last_error.as_ref().map_or_else(
        || {
            let dest = task.destination.as_ref().map_or_else(
                || "–".to_string(),
                |p| sanitize_single_line(&p.display().to_string()),
            );
            kit::fields(theme, &[("Saving to", dest)], dw)
        },
        |err| {
            Line::styled(
                truncate_to_width(&format!("✗ {}", sanitize_single_line(err)), dw),
                theme.err,
            )
        },
    );
    let lines = vec![
        Line::styled(truncate_to_width(&task_name(task), dw), theme.title),
        kit::fields(theme, &stats, dw),
        last,
    ];
    frame.render_widget(Paragraph::new(lines), d_inner);
    hit
}
