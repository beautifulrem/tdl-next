use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::state::TuiApp;
use crate::text::{sanitize_single_line, truncate_to_width};
use crate::ui::kit::{self, Align, ListRender};

pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect, _compact_title: bool) {
    let (rows, offset) = draw(frame, app, area);
    app.hitboxes.primary_list_area = rows;
    app.hitboxes.primary_list_offset = offset;
}

fn draw(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) -> (Option<Rect>, usize) {
    let theme = &app.theme;
    let (list_area, settings_area) = if area.width >= 48 && area.height >= 12 {
        let [list, settings] =
            Layout::vertical([Constraint::Min(5), Constraint::Length(4)]).areas(area);
        (list, Some(settings))
    } else {
        (area, None)
    };

    if let Some(s_area) = settings_area {
        let block = kit::panel(theme, "Settings", None, false, s_area.width);
        let inner = block.inner(s_area);
        frame.render_widget(block, s_area);
        let w = usize::from(inner.width);
        let mut lines = vec![kit::fields(
            theme,
            &[
                ("Colors", format!("{} (t)", app.theme.color_mode.label())),
                (
                    "Mouse",
                    if app.config.mouse_enabled {
                        "on"
                    } else {
                        "off"
                    }
                    .to_string(),
                ),
                (
                    "Downloads",
                    sanitize_single_line(&app.config.download_dir.display().to_string()),
                ),
            ],
            w,
        )];
        lines.push(if let Some(err) = &app.accounts_error {
            Line::styled(
                truncate_to_width(&format!("✗ {}", sanitize_single_line(err)), w),
                theme.err,
            )
        } else if let Some(doc) = &app.doctor_report {
            kit::fields(
                theme,
                &[
                    ("Threads", doc.config.threads.to_string()),
                    ("Parallel files", doc.config.limit.to_string()),
                    ("Connections", doc.config.pool_size.to_string()),
                    ("Part size", format!("{} KiB", doc.config.part_size / 1024)),
                ],
                w,
            )
        } else {
            Line::default()
        });
        frame.render_widget(Paragraph::new(lines), inner);
    }

    let accounts = app.filtered_accounts();
    let title = if app.accounts_error.is_some() {
        "Accounts [!]"
    } else {
        "Accounts"
    };
    let block = kit::panel(theme, title, Some(accounts.len()), true, list_area.width);
    let inner = block.inner(list_area);
    frame.render_widget(block, list_area);
    if inner.height == 0 || inner.width == 0 {
        return (None, 0);
    }
    let w = usize::from(inner.width);

    if accounts.is_empty() {
        let hint = kit::key_hints(
            theme,
            &[
                ("c", "sign in"),
                ("Q", "QR sign-in"),
                ("i", "import Telegram Desktop"),
            ],
            w,
        )
        .centered();
        kit::empty_state(frame, inner, theme, "No accounts yet.", hint);
        return (Some(inner), 0);
    }

    let wide = w >= 60;
    let fixed: &[usize] = if wide {
        &[1, 14, 10, 5, 8]
    } else {
        &[1, 14, 10]
    };
    let user_w = kit::flex_width(w, fixed);
    let header = {
        let mut cells = vec![
            (String::new(), 1, Align::Left, theme.muted),
            ("Namespace".to_string(), 14, Align::Left, theme.muted),
            ("Status".to_string(), 10, Align::Left, theme.muted),
            ("User".to_string(), user_w, Align::Left, theme.muted),
        ];
        if wide {
            cells.push(("DC".to_string(), 5, Align::Left, theme.muted));
            cells.push(("App".to_string(), 8, Align::Left, theme.muted));
        }
        kit::row(cells)
    };
    let (rows, start) = ListRender {
        header: Some(header),
        total: accounts.len(),
        selected: app.accounts_selected,
        highlight: Some(theme.selection),
        theme,
        row: |idx: usize, _width: usize| {
            let acc = accounts[idx];
            let active = acc.namespace == app.active_namespace;
            let user = acc.username.as_deref().map_or_else(
                || {
                    acc.user_id
                        .map_or_else(|| "–".to_string(), |id| id.to_string())
                },
                |u| format!("@{u}"),
            );
            let (status, status_style) = if acc.authenticated {
                ("signed in", theme.ok)
            } else {
                ("signed out", theme.muted)
            };
            let mut cells = vec![
                (
                    if active { "●" } else { " " }.to_string(),
                    1,
                    Align::Left,
                    theme.accent,
                ),
                (
                    acc.namespace.to_string(),
                    14,
                    Align::Left,
                    if active { theme.title } else { theme.base },
                ),
                (status.to_string(), 10, Align::Left, status_style),
                (user, user_w, Align::Left, theme.base),
            ];
            if wide {
                cells.push((format!("DC {}", acc.home_dc), 5, Align::Left, theme.muted));
                cells.push((
                    sanitize_single_line(&acc.app_kind),
                    8,
                    Align::Left,
                    theme.muted,
                ));
            }
            let mut line = kit::row(cells);
            if active {
                line.spans.push(Span::styled("  active", theme.accent));
            }
            line
        },
    }
    .render(frame, inner);
    (Some(rows), start)
}
