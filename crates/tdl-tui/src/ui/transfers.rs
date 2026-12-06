use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use tdl_core::text::percent;
use tdl_core::{TransferState, format_binary_bytes};
use tdl_engine::TaskProgressSnapshot;

use crate::state::TuiApp;
use crate::text::{format_duration_secs, format_rate, truncate_to_width};
use crate::theme::TuiTheme;
use crate::ui::kit::{self, Align, ListRender};

fn transfers_header(theme: &TuiTheme, tier: u8, name_w: usize, bar_w: usize) -> Line<'static> {
    let mut cells = vec![
        (String::new(), 1, Align::Left, theme.muted),
        ("Name".to_string(), name_w, Align::Left, theme.muted),
    ];
    if tier >= 1 {
        cells.push(("Progress".to_string(), bar_w, Align::Left, theme.muted));
    }
    cells.push((String::new(), 4, Align::Right, theme.muted));
    if tier == 2 {
        cells.push(("Size".to_string(), 9, Align::Right, theme.muted));
    }
    if tier >= 1 {
        cells.push(("Speed".to_string(), 11, Align::Right, theme.muted));
    }
    if tier == 2 {
        cells.push(("ETA".to_string(), 6, Align::Right, theme.muted));
    }
    kit::row(cells)
}

fn transfer_row(
    theme: &TuiTheme,
    snap: &TaskProgressSnapshot,
    name: String,
    ticks: u64,
    tier: u8,
    name_w: usize,
    bar_w: usize,
) -> Line<'static> {
    let ratio = kit::ratio(snap.bytes_done, snap.total_bytes);
    let complete = snap.state == TransferState::Completed;
    let pct = format!("{}%", percent(snap.bytes_done, snap.total_bytes, complete));
    let mut spans = vec![kit::state_glyph(theme, snap.state, ticks), Span::raw("  ")];
    spans.extend(kit::row(vec![(name, name_w, Align::Left, theme.base)]).spans);
    if tier >= 1 {
        spans.push(Span::raw("  "));
        spans.extend(kit::bar(theme, ratio, bar_w));
    }
    let speed = if snap.bytes_per_sec == 0 {
        "–".to_string()
    } else {
        format_rate(snap.bytes_per_sec)
    };
    let eta = snap
        .eta_seconds
        .map_or_else(|| "–".to_string(), format_duration_secs);
    let mut tail = vec![(pct, 4, Align::Right, theme.base)];
    if tier == 2 {
        tail.push((
            format_binary_bytes(snap.total_bytes),
            9,
            Align::Right,
            theme.muted,
        ));
    }
    if tier >= 1 {
        tail.push((speed, 11, Align::Right, theme.base));
    }
    if tier == 2 {
        tail.push((eta, 6, Align::Right, theme.muted));
    }
    spans.push(Span::raw("  "));
    spans.extend(kit::row(tail).spans);
    Line::from(spans)
}

fn transfer_detail_lines(
    theme: &TuiTheme,
    snap: &TaskProgressSnapshot,
    name: &str,
    dw: usize,
) -> Vec<Line<'static>> {
    let ratio = kit::ratio(snap.bytes_done, snap.total_bytes);
    let complete = snap.state == TransferState::Completed;
    let pct = format!(
        " {:>3}%",
        percent(snap.bytes_done, snap.total_bytes, complete)
    );
    let mut bar_line = kit::bar(theme, ratio, dw.saturating_sub(pct.len()));
    bar_line.push(Span::styled(pct, theme.base));
    let workers = if snap.target_workers == 0 {
        "–".to_string()
    } else {
        format!("{}/{}", snap.active_workers, snap.target_workers)
    };
    vec![
        Line::styled(truncate_to_width(name, dw), theme.title),
        Line::from(bar_line),
        kit::fields(
            theme,
            &[
                ("State", kit::state_label(snap.state).to_string()),
                (
                    "Done",
                    format!(
                        "{} of {}",
                        format_binary_bytes(snap.bytes_done),
                        format_binary_bytes(snap.total_bytes)
                    ),
                ),
                ("Speed", format_rate(snap.bytes_per_sec)),
                (
                    "ETA",
                    snap.eta_seconds
                        .map_or_else(|| "–".to_string(), format_duration_secs),
                ),
                ("Workers", workers),
            ],
            dw,
        ),
    ]
}

/// Draws the view and returns the clickable rows area with its first visible index.
pub(super) fn draw(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) -> (Option<Rect>, usize) {
    let items = app.filtered_active_transfers();
    let (list_area, detail_area) =
        kit::split_detail(area, app.show_transfer_detail && !items.is_empty(), 5);

    let block = kit::panel(
        &app.theme,
        "Transfers",
        Some(items.len()),
        true,
        list_area.width,
    );
    let inner = block.inner(list_area);
    frame.render_widget(block, list_area);
    if inner.height == 0 || inner.width == 0 {
        return (None, 0);
    }

    if items.is_empty() {
        let hint = kit::key_hints(
            &app.theme,
            &[("4", "browse chats"), ("2", "open queue")],
            usize::from(inner.width),
        )
        .centered();
        kit::empty_state(
            frame,
            inner,
            &app.fx,
            &app.theme,
            "Nothing is downloading.",
            hint,
        );
        return (Some(inner), 0);
    }

    let theme = &app.theme;
    let w = usize::from(inner.width);
    // Wide: name, bar, %, size, speed, ETA. Medium: name, bar, %, speed. Narrow: name, %.
    let tier = if w >= 92 {
        2
    } else if w >= 52 {
        1
    } else {
        0
    };
    let bar_w = match tier {
        2 => (w / 5).clamp(12, 24),
        1 => 10,
        _ => 0,
    };
    let fixed: &[usize] = match tier {
        2 => &[1, bar_w, 4, 9, 11, 6],
        1 => &[1, bar_w, 4, 11],
        _ => &[1, 4],
    };
    let name_w = kit::flex_width(w, fixed);
    let header = transfers_header(theme, tier, name_w, bar_w);

    let ticks = app.ticks;
    let names: Vec<String> = items
        .iter()
        .map(|s| app.task_display_name(s.task_id))
        .collect();
    let (rows_area, start) = ListRender {
        header: Some(header),
        total: items.len(),
        selected: app.transfers_selected,
        highlight: Some(theme.selection),
        theme,
        row: |idx: usize| {
            transfer_row(
                theme,
                &items[idx],
                names[idx].clone(),
                ticks,
                tier,
                name_w,
                bar_w,
            )
        },
    }
    .render(frame, inner);
    let hit = (Some(rows_area), start);

    if let (Some(d_area), Some(snap)) = (detail_area, items.get(app.transfers_selected)) {
        let name = &names[app.transfers_selected];
        kit::render_detail_panel(frame, theme, d_area, |dw| {
            transfer_detail_lines(theme, snap, name, dw)
        });
    }
    hit
}
