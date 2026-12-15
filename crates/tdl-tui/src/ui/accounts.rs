use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use crate::state::TuiApp;
use crate::text::{sanitize_single_line, truncate_to_width};
use crate::ui::kit::{self, Align, ListRender};

/// Draws the view and returns the clickable rows area with its first visible index.
pub(super) fn draw(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) -> (Option<Rect>, usize) {
    let theme = &app.theme;
    let (list_area, settings_area) = if area.width >= 48 && area.height >= 12 {
        let [list, settings] = Layout::vertical([Constraint::Min(5), Constraint::Length(4)])
            .spacing(kit::JOIN)
            .areas(area);
        (list, Some(settings))
    } else {
        (area, None)
    };

    let accounts = app.filtered_accounts();
    let title = if app.accounts.error.is_some() {
        "Accounts [!]"
    } else {
        "Accounts"
    };
    let list_hit = if let Some(inner) =
        kit::render_panel(frame, theme, list_area, title, Some(accounts.len()), true)
    {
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
            kit::empty_state(frame, inner, &app.fx, theme, "No accounts yet.", hint);
            (Some(inner), 0)
        } else {
            let wide = w >= 60;
            let fixed: &[usize] = if wide {
                &[1, 14, 10, 5, 8]
            } else {
                &[1, 14, 10]
            };
            let user_w = kit::flex_width(w, fixed);
            let header = kit::header(
                theme,
                &[
                    ("", 1, Align::Left),
                    ("Namespace", 14, Align::Left),
                    ("Status", 10, Align::Left),
                    ("User", user_w, Align::Left),
                    ("DC", if wide { 5 } else { 0 }, Align::Left),
                    ("App", if wide { 8 } else { 0 }, Align::Left),
                ],
            );
            let (rows, start) = ListRender {
                header: Some(header),
                total: accounts.len(),
                selected: app.accounts.selected,
                highlight: Some(theme.selection),
                theme,
                row: |idx: usize| {
                    let acc = accounts[idx];
                    let active = acc.namespace == app.active_namespace;
                    let user = acc.username.as_deref().map_or_else(
                        || {
                            acc.user_id
                                .map_or_else(|| "–".to_string(), |id| id.to_string())
                        },
                        |u| format!("@{}", sanitize_single_line(u)),
                    );
                    let (status, status_style) = if acc.authenticated {
                        ("signed in", theme.ok)
                    } else if acc.user_id.is_some() {
                        ("profile", theme.muted)
                    } else {
                        ("signed out", theme.muted)
                    };
                    let dc = wide.then(|| format!("DC {}", acc.home_dc));
                    let app_kind = wide.then(|| sanitize_single_line(&acc.app_kind));
                    kit::row(&[
                        (if active { "●" } else { " " }, 1, Align::Left, theme.accent),
                        (
                            acc.namespace.as_str(),
                            14,
                            Align::Left,
                            if active { theme.title } else { theme.base },
                        ),
                        (status, 10, Align::Left, status_style),
                        (&user, user_w, Align::Left, theme.base),
                        (
                            dc.as_deref().unwrap_or(""),
                            if wide { 5 } else { 0 },
                            Align::Left,
                            theme.muted,
                        ),
                        (
                            app_kind.as_deref().unwrap_or(""),
                            if wide { 8 } else { 0 },
                            Align::Left,
                            theme.muted,
                        ),
                    ])
                },
            }
            .render(frame, inner);
            (Some(rows), start)
        }
    } else {
        (None, 0)
    };

    if let Some(s_area) = settings_area {
        draw_settings_panel(frame, app, s_area);
    }
    list_hit
}

fn draw_settings_panel(frame: &mut Frame<'_>, app: &TuiApp, s_area: Rect) {
    let theme = &app.theme;
    let Some(inner) = kit::render_panel(frame, theme, s_area, "Settings", None, true) else {
        return;
    };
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
    lines.push(if let Some(err) = &app.accounts.error {
        Line::styled(
            truncate_to_width(&format!("✗ {}", sanitize_single_line(err)), w),
            theme.err,
        )
    } else if let Some(doc) = &app.network.doctor_report {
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
