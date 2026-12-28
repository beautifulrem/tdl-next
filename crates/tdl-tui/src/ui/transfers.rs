use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use tdl_core::text::percent;
use tdl_core::{TransferState, format_binary_bytes};
use tdl_engine::TaskProgressSnapshot;

use crate::state::TuiApp;
use crate::text::{format_duration_secs, format_rate, truncate_to_width};
use crate::theme::TuiTheme;
use crate::ui::kit::{self, Align};

fn transfers_header(theme: &TuiTheme, tier: u8, name_w: usize, bar_w: usize) -> Line<'static> {
    kit::header(
        theme,
        &[
            ("", 1, Align::Left),
            ("Name", name_w, Align::Left),
            ("Progress", bar_w, Align::Left),
            ("", 4, Align::Right),
            ("Size", if tier == 2 { 9 } else { 0 }, Align::Right),
            ("Speed", if tier >= 1 { 11 } else { 0 }, Align::Right),
            ("ETA", if tier == 2 { 6 } else { 0 }, Align::Right),
        ],
    )
}

fn transfer_row(
    theme: &TuiTheme,
    snap: &TaskProgressSnapshot,
    name: &str,
    ticks: u64,
    tier: u8,
    name_w: usize,
    bar_w: usize,
) -> Line<'static> {
    let ratio = kit::ratio(snap.bytes_done, snap.total_bytes);
    let complete = snap.state == TransferState::Completed;
    let pct = format!("{}%", percent(snap.bytes_done, snap.total_bytes, complete));
    let mut spans = vec![kit::state_glyph(theme, snap.state, ticks)];
    if name_w > 0 {
        spans.push(Span::raw("  "));
        spans.extend(kit::row(&[(name, name_w, Align::Left, theme.base)]).spans);
    }
    if tier >= 1 {
        spans.push(Span::raw("  "));
        spans.extend(kit::bar(theme, ratio, bar_w));
    }
    let size = (tier == 2).then(|| format_binary_bytes(snap.total_bytes));
    let speed = (tier >= 1).then(|| {
        if snap.bytes_per_sec == 0 {
            "–".to_string()
        } else {
            format_rate(snap.bytes_per_sec)
        }
    });
    let eta = (tier == 2).then(|| {
        snap.eta_seconds
            .map_or_else(|| "–".to_string(), format_duration_secs)
    });
    spans.push(Span::raw("  "));
    spans.extend(
        kit::row(&[
            (&pct, 4, Align::Right, theme.base),
            (
                size.as_deref().unwrap_or(""),
                if tier == 2 { 9 } else { 0 },
                Align::Right,
                theme.muted,
            ),
            (
                speed.as_deref().unwrap_or(""),
                if tier >= 1 { 11 } else { 0 },
                Align::Right,
                theme.base,
            ),
            (
                eta.as_deref().unwrap_or(""),
                if tier == 2 { 6 } else { 0 },
                Align::Right,
                theme.muted,
            ),
        ])
        .spans,
    );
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
    let (Some(inner), detail_area) = kit::transfer_panel(frame, app, area, items.len()) else {
        return (None, 0);
    };

    if items.is_empty() {
        if !app.filter_query.trim().is_empty() {
            kit::filtered_empty_state(
                frame,
                inner,
                &app.fx,
                &app.theme,
                "No matching transfers.",
                ("Esc", "clear filter"),
            );
            return (Some(inner), 0);
        }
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
    let (rows_area, start) = kit::render_table(
        frame,
        inner,
        theme,
        header,
        app.transfers.selected,
        items.iter(),
        |snap| {
            let name = app.task_display_name(snap.task_id);
            transfer_row(theme, snap, &name, ticks, tier, name_w, bar_w)
        },
    );

    if let (Some(d_area), Some(snap)) = (detail_area, items.get(app.transfers.selected)) {
        let name = app.task_display_name(snap.task_id);
        kit::render_detail_panel(frame, theme, d_area, |dw| {
            transfer_detail_lines(theme, snap, &name, dw)
        });
    }
    (Some(rows_area), start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TuiColorMode;
    use tdl_core::{Namespace, TransferId, TransferKind};

    #[test]
    fn narrow_transfer_row_matches_header_width_when_name_column_omitted() {
        let theme = TuiTheme::from_mode(TuiColorMode::Mono);
        let snap = TaskProgressSnapshot {
            task_id: TransferId::new(),
            namespace: Namespace::default(),
            kind: TransferKind::Download,
            state: TransferState::Running,
            bytes_done: 50,
            total_bytes: 100,
            chunks_done: 1,
            total_chunks: 2,
            bytes_per_sec: 1024,
            eta_seconds: Some(1),
            active_workers: 1,
            target_workers: 1,
            updated_at_ms: 0,
        };
        for inner_w in 7..=12 {
            let name_w = kit::flex_width(inner_w, &[1, 4]);
            let header = transfers_header(&theme, 0, name_w, 0);
            let row = transfer_row(&theme, &snap, "clip.mp4", 0, 0, name_w, 0);
            assert_eq!(
                row.width(),
                header.width(),
                "inner_w={inner_w} name_w={name_w}: row {:?} vs header {:?}",
                row.to_string(),
                header.to_string(),
            );
            assert!(
                row.width() <= inner_w,
                "inner_w={inner_w}: row {:?} overflows inner width",
                row.to_string()
            );
        }
    }
}
