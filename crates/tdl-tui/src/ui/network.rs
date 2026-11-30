use std::collections::BTreeMap;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Sparkline;
use tdl_engine::RateLimitKind;

use crate::state::TuiApp;
use crate::text::{format_rate, sanitize_single_line};
use crate::theme::TuiTheme;
use crate::ui::kit::{self, ListRender};

const LABEL_W: usize = 9;

const fn wait_label(kind: RateLimitKind) -> &'static str {
    match kind {
        RateLimitKind::FloodWait => "flood wait",
        RateLimitKind::FloodPremiumWait => "premium flood wait",
        RateLimitKind::SlowmodeWait => "slow mode",
        RateLimitKind::TakeoutInitDelay => "takeout delay",
    }
}

const fn on_off(flag: bool) -> &'static str {
    if flag { "on" } else { "off" }
}

/// A dim fixed-width label followed by the value.
fn info(theme: &TuiTheme, label: &str, value: String, style: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<LABEL_W$}"), theme.muted),
        Span::styled(value, style),
    ])
}

fn dc_label(dc: Option<i32>) -> String {
    dc.map_or_else(|| "–".to_string(), |dc| format!("DC {dc}"))
}

pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect, _compact_title: bool) {
    let (rows, offset) = draw(frame, app, area);
    app.hitboxes.primary_list_area = rows;
    app.hitboxes.primary_list_offset = offset;
}

fn draw(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) -> (Option<Rect>, usize) {
    let theme = &app.theme;
    let body_area = if area.width >= 30 && area.height >= 12 {
        let [spark, body] = Layout::vertical([Constraint::Length(6), Constraint::Min(4)])
            .spacing(kit::JOIN)
            .areas(area);
        let now = app.throughput_history.back().copied().unwrap_or(0);
        let peak = app.throughput_history.iter().copied().max().unwrap_or(0);
        let block = kit::panel(theme, "Throughput", None, false, spark.width).title(
            Line::from(vec![
                Span::styled(" now ", theme.muted),
                Span::styled(format_rate(now), theme.accent),
                Span::styled("  peak ", theme.muted),
                Span::styled(format!("{} ", format_rate(peak)), theme.base),
            ])
            .right_aligned(),
        );
        let data: Vec<u64> = app.throughput_history.iter().copied().collect();
        // Show the newest samples when the history is wider than the panel.
        let inner_w = usize::from(spark.width.saturating_sub(2));
        let data = &data[data.len().saturating_sub(inner_w)..];
        frame.render_widget(
            Sparkline::default()
                .block(block)
                .data(data)
                .style(theme.accent),
            spark,
        );
        // Heat shading: low bars in Telegram blue, peaks in Rust orange.
        let inner = Rect {
            x: spark.x + 1,
            y: spark.y + 1,
            width: spark.width.saturating_sub(2),
            height: spark.height.saturating_sub(2),
        };
        let rows = f32::from(inner.height.max(2) - 1);
        let buf = frame.buffer_mut();
        for y in inner.top()..inner.bottom() {
            let heat = theme.ink(1.0 - f32::from(y - inner.y) / rows);
            for x in inner.left()..inner.right() {
                if buf[(x, y)].symbol() != " " {
                    let style = buf[(x, y)].style().patch(heat);
                    buf[(x, y)].set_style(style);
                }
            }
        }
        body
    } else {
        area
    };

    let block = kit::panel(theme, "Connections", None, true, body_area.width);
    let inner = block.inner(body_area);
    frame.render_widget(block, body_area);
    if inner.height == 0 || inner.width == 0 {
        return (None, 0);
    }

    let pool = &app.pool_telemetry;
    let mut lines = vec![
        info(
            theme,
            "Pool",
            format!(
                "{} lanes · {} in flight · queue limits {}/{}",
                pool.total_lanes,
                pool.total_in_flight,
                pool.app_hints.small_queue_max_active_operations_count,
                pool.app_hints.large_queue_max_active_operations_count,
            ),
            theme.base,
        ),
        info(
            theme,
            "Clock",
            app.ntp_offset_ms.map_or_else(
                || "not synced yet".to_string(),
                |ms| format!("{ms:+} ms from Telegram"),
            ),
            theme.base,
        ),
    ];
    if let Some(doc) = &app.doctor_report {
        let proxy = &doc.config.proxy;
        let proxy_text = match (&proxy.host, proxy.port) {
            (Some(host), Some(port)) => format!(
                "{} {host}:{port} · TLS verify {}",
                proxy.kind,
                on_off(proxy.tls_verify)
            ),
            _ => proxy.kind.clone(),
        };
        lines.push(info(theme, "Proxy", proxy_text, theme.base));
        let storage_ok = doc.storage.db_strict_perms_ok;
        lines.push(info(
            theme,
            "Storage",
            format!(
                "{} · integrity {} · permissions {} · schema v{}",
                doc.storage.journal_mode,
                doc.storage.integrity_check,
                if storage_ok { "ok" } else { "too open" },
                doc.storage.schema_version
            ),
            if storage_ok { theme.base } else { theme.warn },
        ));
        let conn = &doc.connectivity;
        let mut text = format!(
            "home DC {} · {} DCs · {} media · {} CDN",
            conn.home_dc, conn.primary_dc_count, conn.media_only_dc_count, conn.cdn_dc_count
        );
        if let Some(err) = &conn.dc_options_error {
            text.push_str(&format!(" · {}", sanitize_single_line(err)));
        }
        lines.push(info(
            theme,
            "Network",
            text,
            if conn.dc_options_ok {
                theme.base
            } else {
                theme.warn
            },
        ));
    }
    if let Some(err) = &app.network_error {
        lines.push(info(
            theme,
            "Warning",
            sanitize_single_line(err),
            theme.warn,
        ));
    }
    let dcs: BTreeMap<i32, usize> = pool.lanes_per_dc.iter().map(|(&k, &v)| (k, v)).collect();
    for (dc, lanes) in dcs {
        let media = if pool.media_only_dcs.contains(&dc) {
            " · media only"
        } else {
            ""
        };
        lines.push(info(
            theme,
            &format!("DC {dc}"),
            format!("{lanes} lane{}{media}", if lanes == 1 { "" } else { "s" }),
            theme.base,
        ));
    }
    for cd in &pool.active_cooldowns {
        let peer = cd
            .peer_id
            .map(|p| format!(" · peer {p}"))
            .unwrap_or_default();
        lines.push(Line::from(vec![
            Span::styled("◷ ", theme.warn),
            Span::styled(
                format!("{:<w$}", dc_label(cd.dc_id), w = LABEL_W - 2),
                theme.muted,
            ),
            Span::styled(
                format!(
                    "{}{peer} · {}s left",
                    wait_label(cd.kind),
                    cd.remaining_seconds
                ),
                theme.warn,
            ),
        ]));
    }
    for rl in app.rate_limits.iter().rev() {
        lines.push(Line::from(vec![
            Span::styled("◷ ", theme.warn),
            Span::styled(
                format!("{:<w$}", dc_label(rl.dc_id), w = LABEL_W - 2),
                theme.muted,
            ),
            Span::styled(
                format!(
                    "{} {}s{}",
                    wait_label(rl.kind),
                    rl.wait_seconds,
                    if rl.premium { " · premium" } else { "" }
                ),
                theme.warn,
            ),
        ]));
    }

    let selected = app.network_selected.min(lines.len().saturating_sub(1));
    let (rows, start) = ListRender {
        header: None,
        total: lines.len(),
        selected,
        highlight: Some(theme.selection),
        theme,
        // Paragraph clips anything wider than the panel.
        row: |idx: usize, _width: usize| lines[idx].clone(),
    }
    .render(frame, inner);
    (Some(rows), start)
}
