use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, Paragraph};
use tdl_core::{TransferState, format_binary_bytes};

use crate::state::{TuiApp, task_name};
use crate::text::{pad_to_width, sanitize_single_line, truncate_to_width};
use crate::ui::{make_block, visible_window};

pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect, compact_title: bool) {
    let tasks = app.filtered_queue_tasks();
    let title = if compact_title {
        format!("Queue ({})", tasks.len())
    } else {
        format!(
            "Queue — Tasks ({}) [p:Pause r:Resume x:Cancel]",
            tasks.len()
        )
    };

    let show_detail =
        area.width >= 60 && area.height >= 12 && app.show_transfer_detail && !tasks.is_empty();
    let (list_area, detail_area) = if show_detail {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(5), Constraint::Length(5)])
            .split(area);
        (chunks[0], Some(chunks[1]))
    } else {
        (area, None)
    };

    let inner_w = usize::from(list_area.width.saturating_sub(2));
    let inner_h = usize::from(list_area.height.saturating_sub(2));
    let block = make_block(app, &title, inner_w, true);

    if list_area.height < 3 || list_area.width < 4 {
        frame.render_widget(block, list_area);
        return;
    }

    let inner_rect = block.inner(list_area);

    if tasks.is_empty() {
        let msg = truncate_to_width("Queue is empty for active namespace.", inner_w);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, app.theme.muted))).block(block),
            list_area,
        );
        app.hitboxes.primary_list_area = Some(inner_rect);
        return;
    }

    let (start, end) = visible_window(app.queue_selected, tasks.len(), inner_h);

    let rows: Vec<ListItem<'static>> = tasks[start..end]
        .iter()
        .enumerate()
        .map(|(rel_idx, task)| {
            let idx = start + rel_idx;
            let selected = idx == app.queue_selected;
            let name = task_name(task);
            let total = task.bitmap.total_size();
            let done = task.bitmap.completed_bytes();
            let pct = done
                .saturating_mul(100)
                .checked_div(total)
                .unwrap_or(0)
                .min(100);

            let row_str = if inner_w >= 72 {
                let name_w = inner_w.saturating_sub(42).max(10);
                let err_part = task
                    .last_error
                    .as_deref()
                    .map(|e| format!(" err:{}", sanitize_single_line(e)))
                    .unwrap_or_default();
                format!(
                    "{} {} {:>3}% {:>9} att:{}{}",
                    pad_to_width(&name, name_w),
                    pad_to_width(&task.state.to_string(), 14),
                    pct,
                    pad_to_width(&format_binary_bytes(total), 9),
                    task.attempt,
                    err_part,
                )
            } else if inner_w >= 36 {
                let name_w = inner_w.saturating_sub(18).max(8);
                format!(
                    "{} {} {:>3}%",
                    pad_to_width(&name, name_w),
                    pad_to_width(&task.state.to_string(), 11),
                    pct,
                )
            } else {
                format!(
                    "{} {pct}%",
                    truncate_to_width(&name, inner_w.saturating_sub(5))
                )
            };

            let fitted = pad_to_width(&row_str, inner_w);
            let style = if selected {
                app.theme.selection
            } else {
                match task.state {
                    TransferState::Failed => app.theme.err,
                    TransferState::Paused | TransferState::WaitingRateLimit => app.theme.warn,
                    TransferState::Running | TransferState::Resolving => app.theme.ok,
                    TransferState::Canceled => app.theme.muted,
                    TransferState::Queued | TransferState::Completed => app.theme.base,
                }
            };
            ListItem::new(Line::from(Span::styled(fitted, style)))
        })
        .collect();

    frame.render_widget(List::new(rows).block(block), list_area);

    if let Some(d_area) = detail_area
        && let Some(task) = tasks.get(app.queue_selected)
    {
        let d_inner_w = usize::from(d_area.width.saturating_sub(2));
        let d_block = make_block(app, "Selected Task", d_inner_w, false);
        let done = task.bitmap.completed_bytes();
        let total = task.bitmap.total_size();
        let dest = task.destination.as_ref().map_or_else(
            || "-".to_string(),
            |p| sanitize_single_line(&p.display().to_string()),
        );
        let second_line = if let Some(ref err) = task.last_error {
            Line::from(Span::styled(
                truncate_to_width(&format!("Error: {}", sanitize_single_line(err)), d_inner_w),
                app.theme.err,
            ))
        } else {
            Line::from(Span::styled(
                truncate_to_width(&format!("Dest: {dest}"), d_inner_w),
                app.theme.base,
            ))
        };
        let detail_lines = vec![
            Line::from(Span::styled(
                truncate_to_width(
                    &format!(
                        "{} | {} | {} | {}/{} | attempts={}",
                        task_name(task),
                        task.kind,
                        task.state,
                        format_binary_bytes(done),
                        format_binary_bytes(total),
                        task.attempt,
                    ),
                    d_inner_w,
                ),
                app.theme.base,
            )),
            second_line,
            Line::from(Span::styled(
                truncate_to_width(
                    "Actions: [p] Pause  [r] Resume  [x] Cancel  [Enter] Toggle detail",
                    d_inner_w,
                ),
                app.theme.muted,
            )),
        ];
        frame.render_widget(Paragraph::new(detail_lines).block(d_block), d_area);
    }

    app.hitboxes.primary_list_area = Some(inner_rect);
    app.hitboxes.primary_list_offset = start;
}
