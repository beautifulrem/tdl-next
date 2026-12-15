use std::collections::BTreeMap;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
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

/// Braille dot bits by dot column and row within a cell.
const DOTS: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];
/// How many dot rows the afterglow reaches below the curve.
const GLOW_DEPTH: usize = 12;
/// Brightness of the oldest stretch of curve; anything fainter is afterglow.
const CURVE: f32 = 0.6;
const IDLE: f32 = 0.3;
/// The live endpoint: the newest dot, a little brighter than the curve.
const TIP: f32 = 1.25;

/// Stable pseudo-random value in `0..1` for a particle, so the afterglow travels with its
/// sample instead of flickering between frames.
fn particle(sample: u64, depth: usize) -> f32 {
    let mut z = sample
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(depth as u64)
        .wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z ^= z >> 29;
    z = z.wrapping_mul(0x94D0_49BB_1331_11EB);
    ((z >> 40) as f32) / (1u64 << 24) as f32
}

/// Photon trace: a one-dot braille curve with one 100 ms sample per dot column, newest at
/// the right edge, where the live dot is a little brighter. A sparse afterglow of particles
/// thins and fades below it; the rest stays empty. Hue runs across the screen as the
/// frame's rim light does. `newest` numbers the last sample; samples keep their cell
/// partner as they scroll, so nothing shimmers. Idle stretches and columns before the
/// first sample are a faint dotted baseline.
fn draw_throughput(buf: &mut Buffer, area: Rect, data: &[u64], newest: u64, theme: &TuiTheme) {
    let cols = usize::from(area.width);
    let rows = usize::from(area.height);
    if cols == 0 || rows == 0 {
        return;
    }
    let (w, h) = (cols * 2, rows * 4);
    // An even sample is the left dot of its cell and waits there for its partner.
    let w_used = w - usize::from(newest.is_multiple_of(2));
    let first = data.len().saturating_sub(w_used);
    let values: Vec<f64> = (first..data.len())
        .map(|i| {
            let win = &data[i.saturating_sub(5)..=i];
            win.iter().map(|&v| v as f64).sum::<f64>() / win.len() as f64
        })
        .collect();
    let peak = values.iter().copied().fold(0.0, f64::max).max(1.0);
    let height = |v: f64| h - 1 - (v / peak * (h - 2) as f64).round() as usize;

    // Per cell: its braille bits and the brightest thing drawn in it.
    let mut cells = vec![(0u8, 0f32); cols * rows];
    let mut dot = |x: usize, y: usize, k: f32| {
        let cell = &mut cells[y / 4 * cols + x / 2];
        // A cell has one color, so particles stay out of cells the curve runs through.
        if k >= CURVE || cell.1 < CURVE {
            cell.0 |= DOTS[x % 2][y % 4];
            cell.1 = cell.1.max(k);
        }
    };
    let lead = w_used - values.len();
    for x in (0..lead).step_by(2) {
        dot(x, h - 1, IDLE);
    }
    let age = |x: usize| CURVE + (1.0 - CURVE) * x as f32 / (w - 1) as f32;
    let mut prev = None;
    let mut floor = Vec::with_capacity(values.len());
    for (i, &v) in values.iter().enumerate() {
        let y = height(v);
        // Reach toward the previous sample so steep slopes stay joined.
        let (top, bottom) = match prev {
            Some(p) if p > y + 1 => (y, p - 1),
            Some(p) if p + 1 < y => (p + 1, y),
            _ => (y, y),
        };
        let idle = top == h - 1;
        prev = Some(y);
        floor.push(bottom);
        for y in top..=bottom {
            if !idle {
                dot(lead + i, y, age(lead + i));
            } else if (lead + i).is_multiple_of(2) {
                dot(lead + i, y, IDLE);
            }
        }
    }
    if let Some(y) = prev {
        dot(lead + values.len() - 1, y, TIP);
    }
    for (i, &bottom) in floor.iter().enumerate() {
        let sample = newest.wrapping_sub((floor.len() - 1 - i) as u64);
        for depth in 2..=GLOW_DEPTH.min(h - 1 - bottom) {
            let fade = 1.0 - depth as f32 / (GLOW_DEPTH + 1) as f32;
            if particle(sample, depth) < 0.35 * fade * fade {
                dot(lead + i, bottom + depth, 0.1 + 0.4 * fade);
            }
        }
    }

    let span = f32::from(buf.area.width.max(2) - 1);
    for (i, &(bits, k)) in cells.iter().enumerate() {
        if bits == 0 {
            continue;
        }
        let x = area.x + (i % cols) as u16;
        let y = area.y + (i / cols) as u16;
        let t = f32::from(x - buf.area.x) / span;
        if let Some(ch) = char::from_u32(0x2800 + u32::from(bits)) {
            buf[(x, y)].set_char(ch).set_style(theme.glow(t, k));
        }
    }
}

/// Draws the view and returns the clickable rows area with its first visible index.
pub(super) fn draw(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) -> (Option<Rect>, usize) {
    let theme = &app.theme;
    let body_area = if area.width >= 30 && area.height >= 12 {
        let chart = if area.height >= 24 { 8 } else { 6 };
        let [spark, body] = Layout::vertical([Constraint::Length(chart), Constraint::Min(4)])
            .spacing(kit::JOIN)
            .areas(area);
        let now = app.network.throughput_history.back().copied().unwrap_or(0);
        let peak = app
            .network
            .throughput_history
            .iter()
            .copied()
            .max()
            .unwrap_or(0);
        let block = kit::panel(theme, "Throughput", None, true, spark.width).title(
            Line::from(vec![
                Span::styled(" now ", theme.muted),
                Span::styled(format_rate(now), theme.accent),
                Span::styled("  peak ", theme.muted),
                Span::styled(format!("{} ", format_rate(peak)), theme.base),
            ])
            .right_aligned(),
        );
        let inner = block.inner(spark);
        frame.render_widget(block, spark);
        let data: Vec<u64> = app.network.throughput_history.iter().copied().collect();
        draw_throughput(frame.buffer_mut(), inner, &data, app.ticks, theme);
        body
    } else {
        area
    };

    let Some(inner) = kit::render_panel(frame, theme, body_area, "Connections", None, true) else {
        return (None, 0);
    };

    let lines = build_diagnostic_lines(app);
    let selected = app.network.selected.min(lines.len().saturating_sub(1));
    let (rows, start) = ListRender {
        header: None,
        total: lines.len(),
        selected,
        highlight: Some(theme.selection),
        theme,
        // Paragraph clips anything wider than the panel.
        row: |idx: usize| lines[idx].clone(),
    }
    .render(frame, inner);
    (Some(rows), start)
}

fn cooldown_row(theme: &TuiTheme, dc_id: Option<i32>, detail: String) -> Line<'static> {
    Line::from(vec![
        Span::styled("◷ ", theme.warn),
        Span::styled(
            format!("{:<w$}", dc_label(dc_id), w = LABEL_W - 2),
            theme.muted,
        ),
        Span::styled(detail, theme.warn),
    ])
}

fn build_diagnostic_lines(app: &TuiApp) -> Vec<Line<'static>> {
    let theme = &app.theme;
    let pool = &app.network.pool_telemetry;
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
        {
            let mut clock_text = app
                .network
                .ntp_offset_ms
                .or_else(|| {
                    app.network
                        .doctor_report
                        .as_ref()
                        .and_then(|d| d.ntp.probe_offset_ms)
                })
                .map_or_else(
                    || "SNTP offset not measured".to_string(),
                    |ms| format!("SNTP offset {ms:+} ms"),
                );
            let ntp_probe_err = app
                .network
                .doctor_report
                .as_ref()
                .filter(|d| d.ntp.probe_offset_ms.is_none())
                .and_then(|d| d.ntp.probe_error.as_deref());
            if let Some(err) = ntp_probe_err {
                if app.network.ntp_offset_ms.is_some() {
                    clock_text.insert_str(0, "last ");
                }
                clock_text.push_str(&format!(" · {}", sanitize_single_line(err)));
            }
            info(
                theme,
                "Clock",
                clock_text,
                if ntp_probe_err.is_some() {
                    theme.warn
                } else {
                    theme.base
                },
            )
        },
    ];
    if let Some(doc) = &app.network.doctor_report {
        append_doctor_lines(&mut lines, theme, doc);
    }
    if let Some(err) = &app.network.error {
        lines.push(info(
            theme,
            "Warning",
            sanitize_single_line(err),
            theme.warn,
        ));
    }
    append_connection_lines(&mut lines, theme, &app.network);
    lines
}

fn append_doctor_lines(
    lines: &mut Vec<Line<'static>>,
    theme: &TuiTheme,
    doc: &tdl_engine::DoctorReport,
) {
    let proxy = &doc.config.proxy;
    let mut proxy_text = match (&proxy.host, proxy.port) {
        (Some(host), Some(port)) => {
            let host_disp = if host.contains(':') && !(host.starts_with('[') && host.ends_with(']'))
            {
                format!("[{host}]")
            } else {
                host.clone()
            };
            format!(
                "{} {host_disp}:{port} · TLS verify {}",
                proxy.kind,
                on_off(proxy.tls_verify)
            )
        }
        _ => proxy.kind.clone(),
    };
    let ca_bad = proxy.custom_ca_readable == Some(false);
    if ca_bad {
        proxy_text.push_str(" · custom CA unreadable");
    }
    lines.push(info(
        theme,
        "Proxy",
        proxy_text,
        if ca_bad { theme.warn } else { theme.base },
    ));
    let storage_ok =
        doc.storage.db_strict_perms_ok && doc.storage.integrity_check.eq_ignore_ascii_case("ok");
    lines.push(info(
        theme,
        "Storage",
        format!(
            "{} · integrity {} · permissions {} · schema v{}",
            doc.storage.journal_mode,
            sanitize_single_line(&doc.storage.integrity_check),
            if doc.storage.db_strict_perms_ok {
                "ok"
            } else {
                "too open"
            },
            doc.storage.schema_version
        ),
        if storage_ok { theme.base } else { theme.warn },
    ));
    let secrets = &doc.secrets;
    let mut secrets_text = format!(
        "{} · {} accounts",
        secrets.active_backend, secrets.stored_accounts_count
    );
    if let Some(err) = &secrets.store_error {
        secrets_text.push_str(&format!(" · {}", sanitize_single_line(err)));
    }
    lines.push(info(
        theme,
        "Secrets",
        secrets_text,
        if secrets.store_error.is_none() {
            theme.base
        } else {
            theme.warn
        },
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

fn append_connection_lines(
    lines: &mut Vec<Line<'static>>,
    theme: &TuiTheme,
    network: &crate::NetworkState,
) {
    let pool = &network.pool_telemetry;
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
        lines.push(cooldown_row(
            theme,
            cd.dc_id,
            format!(
                "{}{peer} · {}s left",
                wait_label(cd.kind),
                cd.remaining_seconds
            ),
        ));
    }
    for rl in network.rate_limits.iter().rev() {
        let peer = rl
            .peer_id
            .map(|p| format!(" · peer {p}"))
            .unwrap_or_default();
        lines.push(cooldown_row(
            theme,
            rl.dc_id,
            format!(
                "{} {}s{}{}",
                wait_label(rl.kind),
                rl.wait_seconds,
                peer,
                if rl.premium { " · premium" } else { "" }
            ),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TuiColorMode;
    use ratatui::style::Color;

    fn chart(theme: &TuiTheme, w: u16, h: u16, data: &[u64], newest: u64) -> Buffer {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        draw_throughput(&mut buf, area, data, newest, theme);
        buf
    }

    #[test]
    fn throughput_chart_is_a_braille_trace() {
        let theme = TuiTheme::from_mode(TuiColorMode::Color).with_truecolor(true);
        let buf = chart(&theme, 4, 3, &[8; 4], 5);
        let sym = |x, y| buf[(x, y)].symbol().to_string();
        assert_eq!(
            sym(0, 2),
            "⡀",
            "columns before the data are a dotted baseline"
        );
        assert_eq!(Some(buf[(0, 2)].fg), theme.glow(0.0, IDLE).fg);
        assert_eq!(sym(2, 0), "⠒", "the curve is one dot thick");
        assert_eq!(sym(3, 0), "⠒", "the newest sample stays on the curve");
        assert_eq!(Some(buf[(3, 0)].fg), theme.glow(1.0, TIP).fg);

        let idle = chart(&theme, 4, 3, &[0; 40], 5);
        assert_eq!(idle[(1, 2)].symbol(), "⡀", "an idle stretch is dotted too");
        assert_eq!(
            idle[(3, 2)].symbol(),
            "⣀",
            "the live dot sits on the baseline"
        );
    }

    #[test]
    fn afterglow_is_faint_and_travels_with_its_samples() {
        let theme = TuiTheme::from_mode(TuiColorMode::Mono);
        let data: Vec<u64> = (0..90u64).map(|i| 500 + i * i % 97).collect();
        let before = chart(&theme, 30, 6, &data[..88], 88);
        let after = chart(&theme, 30, 6, &data, 90);
        let dim = |c: &ratatui::buffer::Cell| c.modifier.contains(ratatui::style::Modifier::DIM);
        assert!((0..30).any(|x| dim(&before[(x, 2)])), "no afterglow");
        assert!(
            (0..30).all(|x| !dim(&before[(x, 5)])),
            "afterglow reaches the floor"
        );
        for y in 0..6 {
            for x in 1..28 {
                assert_eq!(after[(x, y)], before[(x + 1, y)], "cell {x},{y} changed");
            }
        }
    }

    #[test]
    fn throughput_chart_reads_without_color_at_any_size() {
        let theme = TuiTheme::from_mode(TuiColorMode::Mono);
        let data: Vec<u64> = (0..700).map(|i| i * i % 977).collect();
        for (w, h, n) in [(1, 1, 700), (30, 3, 700), (118, 4, 40), (118, 6, 0)] {
            let buf = chart(&theme, w, h, &data[..n], n as u64);
            assert!(buf.content().iter().all(|c| c.fg == Color::Reset));
            assert!(buf.content().iter().any(|c| c.symbol() != " ") || n == 0);
        }
    }

    #[test]
    fn diagnostic_lines_surface_secrets_ntp_ca_errors_ipv6_proxy_and_match_line_count() {
        let theme = TuiTheme::from_mode(TuiColorMode::Color);
        let mut app = TuiApp::new(crate::TuiConfig::default(), theme);
        assert!(
            build_diagnostic_lines(&app)[1]
                .to_string()
                .contains("SNTP offset not measured")
        );
        app.network.ntp_offset_ms = Some(-123);
        assert!(
            build_diagnostic_lines(&app)[1]
                .to_string()
                .contains("SNTP offset -123 ms")
        );
        app.network.doctor_report = Some(tdl_engine::DoctorReport {
            version: "0.1.6".to_string(),
            healthy: false,
            config: tdl_engine::RedactedConfigReport {
                namespace: "default".to_string(),
                data_dir: std::path::PathBuf::from("/tmp/tdln"),
                storage_kind: "sqlite".to_string(),
                app_kind: "builtin".to_string(),
                api_id: 1,
                threads: 4,
                limit: 2,
                pool_size: 4,
                part_size: 524_288,
                reconnect_timeout_ms: None,
                proxy: tdl_engine::RedactedProxyReport {
                    kind: "https".to_string(),
                    host: Some("::1".to_string()),
                    port: Some(8443),
                    has_auth: false,
                    tls: true,
                    tls_verify: true,
                    custom_ca_configured: true,
                    custom_ca_readable: Some(false),
                },
                ntp_server: Some("pool.ntp.org".to_string()),
                mtproto_endpoint: None,
                update_base_url: None,
            },
            storage: tdl_engine::StorageDiagnostics {
                db_path: std::path::PathBuf::from("/tmp/tdln/tdln.sqlite"),
                db_strict_perms_ok: true,
                db_perm_error: None,
                integrity_check: "corrupted".to_string(),
                journal_mode: "wal".to_string(),
                schema_version: 3,
                pending_overlay_bitmaps: 0,
                total_writes: 0,
                wal_checkpoint_count: 0,
                namespaces_count: 1,
            },
            secrets: tdl_engine::SecretDiagnostics {
                active_backend: "encrypted_file".to_string(),
                keyring_probe_ok: false,
                fallback_reason: None,
                stored_accounts_count: 0,
                store_error: Some("vault corrupted".to_string()),
            },
            pool: tdl_engine::DcPoolTelemetry::default(),
            ntp: tdl_engine::NtpDiagnostics {
                configured_server: Some("pool.ntp.org".to_string()),
                cached_offset_ms: None,
                probe_server: Some("pool.ntp.org".to_string()),
                probe_offset_ms: None,
                probe_error: Some("sntp timeout".to_string()),
            },
            connectivity: tdl_engine::ConnectivityDiagnostics {
                home_dc: 2,
                primary_dc_count: 1,
                media_only_dc_count: 0,
                cdn_dc_count: 0,
                dc_options_ok: true,
                dc_options_error: None,
            },
        });

        let lines = build_diagnostic_lines(&app);
        assert_eq!(lines.len(), app.network_line_count());
        assert!(lines[1].to_string().contains("last SNTP offset -123 ms"));
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        let joined = rendered.join("\n");
        assert!(
            joined.contains("sntp timeout"),
            "missing ntp error:\n{joined}"
        );
        assert!(
            joined.contains("[::1]:8443"),
            "missing bracketed IPv6 proxy:\n{joined}"
        );
        assert!(
            joined.contains("custom CA unreadable"),
            "missing custom CA error:\n{joined}"
        );
        assert!(
            joined.contains("vault corrupted"),
            "missing secrets store_error:\n{joined}"
        );
        assert!(
            joined.contains("corrupted"),
            "missing storage integrity status:\n{joined}"
        );
    }
}
