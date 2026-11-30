use std::collections::BTreeMap;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, Paragraph, Sparkline};

use crate::state::TuiApp;
use crate::text::{format_rate, pad_to_width, sanitize_single_line, truncate_to_width};
use crate::ui::{make_block, visible_window};

pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect, compact_title: bool) {
    let show_sparkline = area.width >= 30 && area.height >= 12;
    let (spark_area, body_area) = if show_sparkline {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(5), Constraint::Min(4)])
            .split(area);
        (Some(chunks[0]), chunks[1])
    } else {
        (None, area)
    };

    if let Some(sp_area) = spark_area {
        let sp_inner_w = usize::from(sp_area.width.saturating_sub(2));
        let current_bps = app.throughput_history.back().copied().unwrap_or(0);
        let sp_title = format!("Network Throughput ({})", format_rate(current_bps));
        let sp_block = make_block(app, &sp_title, sp_inner_w, false);
        let data: Vec<u64> = app.throughput_history.iter().copied().collect();
        let spark = Sparkline::default()
            .block(sp_block)
            .data(&data)
            .style(app.theme.ok);
        frame.render_widget(spark, sp_area);
    }

    let title = if compact_title {
        "Network".to_string()
    } else {
        "Network — DC Pool & Diagnostics".to_string()
    };
    let inner_w = usize::from(body_area.width.saturating_sub(2));
    let inner_h = usize::from(body_area.height.saturating_sub(2));
    let block = make_block(app, &title, inner_w, true);

    if body_area.height < 3 || body_area.width < 4 {
        frame.render_widget(block, body_area);
        return;
    }

    let inner_rect = block.inner(body_area);
    app.hitboxes.primary_list_area = Some(inner_rect);

    let mut lines: Vec<(String, bool)> = Vec::new();
    let pool = &app.pool_telemetry;
    lines.push((
        format!(
            "DC Pool: lanes={} in_flight={} hints=({},{}) media_dcs={:?}",
            pool.total_lanes,
            pool.total_in_flight,
            pool.app_hints.small_queue_max_active_operations_count,
            pool.app_hints.large_queue_max_active_operations_count,
            pool.media_only_dcs,
        ),
        false,
    ));

    let ntp_str = app
        .ntp_offset_ms
        .map_or_else(|| "not synced".to_string(), |ms| format!("{ms} ms"));
    lines.push((format!("NTP Offset: {ntp_str}"), false));

    if let Some(ref doc) = app.doctor_report {
        lines.push((
            format!(
                "Proxy: {} host={} port={} tls_verify={}",
                doc.config.proxy.kind,
                doc.config.proxy.host.as_deref().unwrap_or("-"),
                doc.config
                    .proxy
                    .port
                    .map_or_else(|| "-".to_string(), |p| p.to_string()),
                doc.config.proxy.tls_verify
            ),
            false,
        ));
        lines.push((
            format!(
                "Storage: {} integrity={} strict_perms={} schema=v{}",
                doc.storage.journal_mode,
                doc.storage.integrity_check,
                doc.storage.db_strict_perms_ok,
                doc.storage.schema_version
            ),
            !doc.storage.db_strict_perms_ok,
        ));
        lines.push((
            format!(
                "Connectivity: home_dc={} dcs={} media_dcs={} cdn_dcs={}{}",
                doc.connectivity.home_dc,
                doc.connectivity.primary_dc_count,
                doc.connectivity.media_only_dc_count,
                doc.connectivity.cdn_dc_count,
                doc.connectivity
                    .dc_options_error
                    .as_deref()
                    .map(|e| format!(" error={}", sanitize_single_line(e)))
                    .unwrap_or_default()
            ),
            !doc.connectivity.dc_options_ok,
        ));
    }
    if let Some(ref err) = app.network_error {
        lines.push((
            format!("Diagnostics warning: {}", sanitize_single_line(err)),
            true,
        ));
    }

    let sorted_dcs: BTreeMap<i32, usize> =
        pool.lanes_per_dc.iter().map(|(&k, &v)| (k, v)).collect();
    for (dc, lanes) in sorted_dcs {
        let media_tag = if pool.media_only_dcs.contains(&dc) {
            " [media_only]"
        } else {
            ""
        };
        lines.push((format!("  DC {dc}: {lanes} lane(s){media_tag}"), false));
    }

    for cd in &pool.active_cooldowns {
        lines.push((
            format!(
                "  Cooldown: {:?} dc={:?} peer={:?} rem={}s",
                cd.kind, cd.dc_id, cd.peer_id, cd.remaining_seconds
            ),
            true,
        ));
    }

    for rl in app.rate_limits.iter().rev() {
        lines.push((
            format!(
                "  RateLimit: {:?} dc={:?} wait={}s premium={}",
                rl.kind, rl.dc_id, rl.wait_seconds, rl.premium
            ),
            true,
        ));
    }

    if lines.is_empty() {
        let msg = truncate_to_width("No network diagnostics yet (press R to refresh).", inner_w);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, app.theme.muted))).block(block),
            body_area,
        );
        return;
    }

    let selected_idx = app.network_selected.min(lines.len().saturating_sub(1));
    let (start, end) = visible_window(selected_idx, lines.len(), inner_h);
    app.hitboxes.primary_list_offset = start;

    let items: Vec<ListItem<'static>> = lines[start..end]
        .iter()
        .enumerate()
        .map(|(rel_idx, (text, is_warn))| {
            let idx = start + rel_idx;
            let fitted = pad_to_width(text, inner_w);
            let style = if idx == selected_idx {
                app.theme.selection
            } else if *is_warn {
                app.theme.warn
            } else {
                app.theme.base
            };
            ListItem::new(Line::from(Span::styled(fitted, style)))
        })
        .collect();

    frame.render_widget(List::new(items).block(block), body_area);
}
