use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, Paragraph};
use tdl_core::{TransferState, format_binary_bytes};

use crate::state::TuiApp;
use crate::text::{format_duration_secs, pad_to_width, sanitize_single_line, truncate_to_width};
use crate::ui::{make_block, visible_window};

pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect, compact_title: bool) {
    let entries = app.filtered_history();
    let title = if compact_title {
        format!("History ({})", entries.len())
    } else {
        format!("History — Completed Transfers ({})", entries.len())
    };

    let inner_w = usize::from(area.width.saturating_sub(2));
    let inner_h = usize::from(area.height.saturating_sub(2));
    let block = make_block(app, &title, inner_w, true);

    if area.height < 3 || area.width < 4 {
        frame.render_widget(block, area);
        return;
    }

    let inner_rect = block.inner(area);

    if entries.is_empty() {
        let msg = truncate_to_width("No transfer history recorded yet.", inner_w);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, app.theme.muted))).block(block),
            area,
        );
        app.hitboxes.primary_list_area = Some(inner_rect);
        return;
    }

    let (start, end) = visible_window(app.history_selected, entries.len(), inner_h);

    let rows: Vec<ListItem<'static>> = entries[start..end]
        .iter()
        .enumerate()
        .map(|(rel_idx, item)| {
            let idx = start + rel_idx;
            let selected = idx == app.history_selected;
            let dest = item
                .destination
                .as_ref()
                .and_then(|p| p.file_name().and_then(|s| s.to_str()))
                .map(sanitize_single_line)
                .or_else(|| {
                    item.destination
                        .as_ref()
                        .map(|p| sanitize_single_line(&p.display().to_string()))
                })
                .unwrap_or_else(|| format!("task-{}", &item.task_id.to_string()[..8]));
            let dur =
                format_duration_secs(u64::try_from(item.duration_ms.max(0)).unwrap_or(0) / 1000);
            let size = format_binary_bytes(item.total_bytes);

            let row_str = if inner_w >= 72 {
                let dest_w = inner_w.saturating_sub(38).max(12);
                format!(
                    "{} {} {} {} {}",
                    pad_to_width(&dest, dest_w),
                    pad_to_width(&item.kind.to_string(), 8),
                    pad_to_width(&item.final_state.to_string(), 9),
                    pad_to_width(&size, 10),
                    pad_to_width(&dur, 6),
                )
            } else if inner_w >= 36 {
                let dest_w = inner_w.saturating_sub(18).max(8);
                format!(
                    "{} {} {}",
                    pad_to_width(&dest, dest_w),
                    pad_to_width(&item.final_state.to_string(), 9),
                    pad_to_width(&size, 7),
                )
            } else {
                truncate_to_width(&dest, inner_w)
            };

            let fitted = pad_to_width(&row_str, inner_w);
            let style = if selected {
                app.theme.selection
            } else {
                match item.final_state {
                    TransferState::Completed => app.theme.ok,
                    TransferState::Failed => app.theme.err,
                    _ => app.theme.muted,
                }
            };
            ListItem::new(Line::from(Span::styled(fitted, style)))
        })
        .collect();

    frame.render_widget(List::new(rows).block(block), area);
    app.hitboxes.primary_list_area = Some(inner_rect);
    app.hitboxes.primary_list_offset = start;
}
