use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use tdl_core::text::percent;
use tdl_core::{TransferState, format_binary_bytes};

use crate::state::{TuiApp, task_name};
use crate::text::truncate_to_width;
use crate::ui::kit::{self, Align};

/// Draws the view and returns the clickable rows area with its first visible index.
pub(super) fn draw(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) -> (Option<Rect>, usize) {
    let tasks = app.filtered_queue_tasks();
    let (Some(inner), detail_area) = kit::transfer_panel(frame, app, area, tasks.len()) else {
        return (None, 0);
    };
    let theme = &app.theme;
    if tasks.is_empty() {
        if !app.filter_query.trim().is_empty() {
            kit::filtered_empty_state(
                frame,
                inner,
                &app.fx,
                theme,
                "No matching queue tasks.",
                ("Esc", "clear filter"),
            );
            return (Some(inner), 0);
        }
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

    let (rows_area, start) = kit::render_table(
        frame,
        inner,
        theme,
        header,
        app.transfers.queue_selected,
        tasks.iter(),
        |task| queue_row(app, task, wide, name_w),
    );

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
    (Some(rows_area), start)
}

fn queue_row(
    app: &TuiApp,
    task: &tdl_core::TransferTask,
    wide: bool,
    name_w: usize,
) -> Line<'static> {
    let theme = &app.theme;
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
    kit::state_row(
        kit::state_glyph(theme, task.state, app.ticks),
        &[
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
        ],
    )
}
