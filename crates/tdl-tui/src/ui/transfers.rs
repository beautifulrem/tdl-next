use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Gauge, List, ListItem, Paragraph};
use tdl_core::format_binary_bytes;

use crate::state::TuiApp;
use crate::text::{format_duration_secs, format_rate, pad_to_width, truncate_to_width};
use crate::ui::{make_block, visible_window};

pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect, compact_title: bool) {
    let items = app.filtered_active_transfers();
    let title = if compact_title {
        format!("Transfers ({})", items.len())
    } else {
        format!("Transfers — Active ({})", items.len())
    };

    let show_detail =
        area.width >= 60 && area.height >= 12 && app.show_transfer_detail && !items.is_empty();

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
    app.hitboxes.primary_list_area = Some(inner_rect);

    if items.is_empty() {
        let msg = truncate_to_width(
            "No active transfers. Press 4 (Chats) or 2 (Queue).",
            inner_w,
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, app.theme.muted))).block(block),
            list_area,
        );
    } else {
        let (start, end) = visible_window(app.transfers_selected, items.len(), inner_h);
        app.hitboxes.primary_list_offset = start;

        let rows: Vec<ListItem<'static>> = items[start..end]
            .iter()
            .enumerate()
            .map(|(rel_idx, snap)| {
                let idx = start + rel_idx;
                let selected = idx == app.transfers_selected;
                let name = app.task_display_name(snap.task_id);
                let pct = snap
                    .bytes_done
                    .saturating_mul(100)
                    .checked_div(snap.total_bytes)
                    .unwrap_or(0)
                    .min(100);

                let line_str = if inner_w >= 74 {
                    let name_w = inner_w.saturating_sub(48).max(10);
                    let eta = snap
                        .eta_seconds
                        .map_or_else(|| "--".to_string(), format_duration_secs);
                    let workers = if snap.active_workers == 0 && snap.target_workers == 0 {
                        "-".to_string()
                    } else {
                        format!("{}/{}", snap.active_workers, snap.target_workers)
                    };
                    format!(
                        "{} {:>3}% {}/{} {} ETA:{} w:{}",
                        pad_to_width(&name, name_w),
                        pct,
                        snap.chunks_done,
                        snap.total_chunks,
                        pad_to_width(&format_rate(snap.bytes_per_sec), 11),
                        pad_to_width(&eta, 6),
                        workers,
                    )
                } else if inner_w >= 40 {
                    let name_w = inner_w.saturating_sub(20).max(8);
                    format!(
                        "{} {:>3}% {}",
                        pad_to_width(&name, name_w),
                        pct,
                        pad_to_width(&format_rate(snap.bytes_per_sec), 11),
                    )
                } else {
                    format!(
                        "{} {pct}%",
                        truncate_to_width(&name, inner_w.saturating_sub(5))
                    )
                };

                let fitted = pad_to_width(&line_str, inner_w);
                let style = if selected {
                    app.theme.selection
                } else {
                    app.theme.base
                };
                ListItem::new(Line::from(Span::styled(fitted, style)))
            })
            .collect();

        frame.render_widget(List::new(rows).block(block), list_area);
    }

    if let Some(d_area) = detail_area {
        let d_inner_w = usize::from(d_area.width.saturating_sub(2));
        let d_block = make_block(app, "Selected Transfer", d_inner_w, false);
        let d_inner = d_block.inner(d_area);
        frame.render_widget(d_block, d_area);

        if let Some(snap) = items.get(app.transfers_selected) {
            let ratio = if snap.total_bytes > 0 {
                (snap.bytes_done as f64 / snap.total_bytes as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let rows = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Length(1),
                    Constraint::Min(1),
                ])
                .split(d_inner);

            let info = format!(
                "{} | state={} | {}/{} ({}/{}) | workers={}",
                app.task_display_name(snap.task_id),
                snap.state,
                format_binary_bytes(snap.bytes_done),
                format_binary_bytes(snap.total_bytes),
                snap.chunks_done,
                snap.total_chunks,
                if snap.active_workers == 0 && snap.target_workers == 0 {
                    "-".to_string()
                } else {
                    format!("{}/{}", snap.active_workers, snap.target_workers)
                }
            );
            frame.render_widget(
                Paragraph::new(truncate_to_width(&info, d_inner_w)).style(app.theme.base),
                rows[0],
            );

            let gauge = Gauge::default()
                .ratio(ratio)
                .gauge_style(app.theme.gauge)
                .style(app.theme.gauge_bg);
            frame.render_widget(gauge, rows[1]);

            if rows.len() >= 3 {
                let actions = truncate_to_width(
                    "Actions: [p] Pause  [r] Resume  [x] Cancel  [Enter] Toggle detail",
                    d_inner_w,
                );
                frame.render_widget(Paragraph::new(actions).style(app.theme.muted), rows[2]);
            }
        } else {
            let empty = truncate_to_width("No active transfer selected.", d_inner_w);
            frame.render_widget(Paragraph::new(empty).style(app.theme.muted), d_inner);
        }
    }
}
