use ratatui::Frame;
use ratatui::layout::Rect;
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

    let inner_w = usize::from(area.width.saturating_sub(2));
    let inner_h = usize::from(area.height.saturating_sub(2));
    let block = make_block(app, &title, inner_w, true);

    if area.height < 3 || area.width < 4 {
        frame.render_widget(block, area);
        return;
    }

    let inner_rect = block.inner(area);

    if tasks.is_empty() {
        let msg = truncate_to_width("Queue is empty for active namespace.", inner_w);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, app.theme.muted))).block(block),
            area,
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
            let pct = done.saturating_mul(100).checked_div(total).unwrap_or(0);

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

    frame.render_widget(List::new(rows).block(block), area);
    app.hitboxes.primary_list_area = Some(inner_rect);
    app.hitboxes.primary_list_offset = start;
}
