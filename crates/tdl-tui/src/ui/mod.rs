pub mod accounts;
pub mod chats;
pub mod history;
pub mod network;
pub mod queue;
pub mod transfers;

use qrcode::QrCode;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use crate::config::TuiView;
use crate::state::{AuthModal, RenderHitboxes, TuiApp};
use crate::text::{
    display_width, sanitize_single_line, tail_to_width, truncate_to_width, wrap_to_width,
};

/// Pure synchronous frame renderer for [`TuiApp`].
pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp) {
    app.clamp_selections();
    let area = frame.area();
    app.terminal_size = (area.width, area.height);
    app.hitboxes = RenderHitboxes::default();

    if area.width < 4 || area.height < 3 {
        let minimal = truncate_to_width(app.active_view.title(), usize::from(area.width));
        frame.render_widget(Paragraph::new(minimal).style(app.theme.header), area);
        return;
    }

    // Ultra-narrow (< 30 cols): single bordered pane with view title in border, plus filter bar if active.
    if area.width < 30 {
        if app.filter_active && area.height >= 4 {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(3), Constraint::Length(1)])
                .split(area);
            render_active_view(frame, app, chunks[0], true);
            render_footer(frame, app, chunks[1]);
        } else {
            render_active_view(frame, app, area, true);
        }
        render_active_overlay(frame, app, area);
        return;
    }

    let show_footer = area.height >= 14 || app.filter_active;
    let constraints = if show_footer {
        vec![
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ]
    } else {
        vec![Constraint::Length(1), Constraint::Min(3)]
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    render_header(frame, app, chunks[0]);
    render_active_view(frame, app, chunks[1], false);
    if show_footer && chunks.len() >= 3 {
        render_footer(frame, app, chunks[2]);
    }

    render_active_overlay(frame, app, area);
}

fn render_active_overlay(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    // Matches `input.rs` priority: auth modal captures input before help overlay.
    if app.auth_modal.is_some() {
        render_auth_modal(frame, app, area);
    } else if app.show_help {
        render_help_overlay(frame, app, area);
    }
}

fn render_header(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }

    if width >= 72 {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut cursor_x = area.x;

        for view in TuiView::ALL {
            let label = format!(" {}:{} ", view.number(), view.title());
            let w = u16::try_from(display_width(&label)).unwrap_or(u16::MAX);
            let style = if view == app.active_view {
                app.theme.active_tab
            } else {
                app.theme.inactive_tab
            };
            if cursor_x.saturating_add(w) <= area.x.saturating_add(area.width) {
                app.hitboxes.header_tabs[view.index()] = Some((
                    Rect {
                        x: cursor_x,
                        y: area.y,
                        width: w,
                        height: 1,
                    },
                    view,
                ));
            }
            cursor_x = cursor_x.saturating_add(w);
            spans.push(Span::styled(label, style));
            if view != TuiView::Accounts {
                spans.push(Span::styled("│", app.theme.border));
                cursor_x = cursor_x.saturating_add(1);
            }
        }

        let used = usize::from(cursor_x.saturating_sub(area.x));
        let rem = width.saturating_sub(used);
        if rem >= 4 {
            let ns_badge = format!(" [ns:{}]", app.active_namespace);
            let fitted = truncate_to_width(&ns_badge, rem);
            spans.push(Span::styled(fitted, app.theme.header));
        }

        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(app.theme.base),
            area,
        );
    } else {
        // Compact single-row header keeping the active view keyword intact on one line.
        let badge = format!(" [{}/6]", app.active_view.number());
        let ns_str = format!(" ns:{}", app.active_namespace);
        let title = app.active_view.title();
        let title_w = display_width(title);
        let badge_w = display_width(&badge);

        let mut spans = vec![Span::styled(title, app.theme.active_tab)];
        let mut used = title_w;

        if used + badge_w <= width {
            spans.push(Span::styled(badge, app.theme.header));
            used += badge_w;
        }
        let rem = width.saturating_sub(used);
        if rem >= 4 {
            spans.push(Span::styled(
                truncate_to_width(&ns_str, rem),
                app.theme.muted,
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(app.theme.base),
            area,
        );
    }
}

fn render_active_view(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect, compact_title: bool) {
    match app.active_view {
        TuiView::Transfers => transfers::render(frame, app, area, compact_title),
        TuiView::Queue => queue::render(frame, app, area, compact_title),
        TuiView::History => history::render(frame, app, area, compact_title),
        TuiView::Chats => chats::render(frame, app, area, compact_title),
        TuiView::Network => network::render(frame, app, area, compact_title),
        TuiView::Accounts => accounts::render(frame, app, area, compact_title),
    }
}

fn render_footer(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }

    if app.filter_active {
        let prefix = "Filter: /";
        let suffix = "  (Enter:apply Esc:clear)";
        let prefix_w = display_width(prefix);
        let input_with_cursor = format!("{}_", sanitize_single_line(&app.filter_query));
        let full = format!("{prefix}{input_with_cursor}{suffix}");
        let text = if display_width(&full) <= width {
            full
        } else {
            let input_budget = width.saturating_sub(prefix_w);
            let visible_input = tail_to_width(&input_with_cursor, input_budget);
            let core = format!("{prefix}{visible_input}");
            let rem = width.saturating_sub(display_width(&core));
            if rem >= 4 {
                format!("{core}{}", truncate_to_width(suffix, rem))
            } else {
                truncate_to_width(&core, width)
            }
        };
        frame.render_widget(Paragraph::new(text).style(app.theme.key_hint), area);
        return;
    }

    let hint = if width >= 54 {
        "?:Help q:Quit Tab:View /:Filter R:Refresh t:Theme"
    } else {
        "?:Help q:Quit Tab:View"
    };
    let hint_w = display_width(hint);

    let left_budget = width.saturating_sub(hint_w + 1);
    let (left_text, left_style) = match (!app.filter_query.is_empty(), app.status.as_ref()) {
        (true, Some(banner)) => {
            let style = if banner.is_error {
                app.theme.err
            } else {
                app.theme.ok
            };
            (format!("[/{}] {}", app.filter_query, banner.message), style)
        }
        (true, None) => (
            format!("Filter='{}' (Esc:clear)", app.filter_query),
            app.theme.key_hint,
        ),
        (false, Some(banner)) => {
            let style = if banner.is_error {
                app.theme.err
            } else {
                app.theme.ok
            };
            (banner.message.clone(), style)
        }
        (false, None) => (
            format!(
                "ns:{} | mode:{}",
                app.active_namespace,
                app.theme.color_mode.label()
            ),
            app.theme.muted,
        ),
    };

    let left_fitted = truncate_to_width(&left_text, left_budget);
    let pad = width
        .saturating_sub(display_width(&left_fitted))
        .saturating_sub(hint_w);
    let line = Line::from(vec![
        Span::styled(left_fitted, left_style),
        Span::styled(" ".repeat(pad), app.theme.base),
        Span::styled(hint, app.theme.muted),
    ]);
    frame.render_widget(Paragraph::new(line).style(app.theme.base), area);
}

fn render_help_overlay(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let modal = centered_rect(area, 64, 18);
    frame.render_widget(Clear, modal);

    let inner_w = usize::from(modal.width.saturating_sub(2));
    let lines = [
        "Keybindings",
        "  1-6 / Tab / BackTab : Switch Views (Transfers..Accounts)",
        "  j/k or Up/Down      : Move selection",
        "  h/l or Left/Right   : Switch pane (Chats / Media)",
        "  g / G               : Jump to top / bottom",
        "  Enter               : Inspect / Load chat / Switch ns",
        "  /  (Esc to clear)   : Filter current view",
        "  p / r / x           : Pause / Resume / Cancel task",
        "  d                   : Download selected media in Chats",
        "  c / Q / i / L       : Auth Code / QR / tdata / Logout",
        "  R / t / Ctrl+L      : Refresh / Cycle theme / Redraw",
        "  ? / Esc             : Toggle or close Help",
        "  q                   : Quit TUI cleanly",
    ];
    let rendered: Vec<Line<'static>> = lines
        .into_iter()
        .map(|ln| Line::from(Span::styled(truncate_to_width(ln, inner_w), app.theme.base)))
        .collect();

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(app.theme.focused_border)
        .title(Span::styled(
            truncate_to_width("Help — Keybindings", inner_w),
            app.theme.title,
        ))
        .style(app.theme.modal_bg);

    frame.render_widget(Paragraph::new(rendered).block(block), modal);
}

fn format_input_field(prefix: &str, value: &str, show_cursor: bool, max_width: usize) -> String {
    let prefix_w = display_width(prefix);
    let content = if show_cursor {
        format!("{}_", sanitize_single_line(value))
    } else {
        sanitize_single_line(value)
    };
    if prefix_w >= max_width {
        return tail_to_width(&content, max_width);
    }
    let val_budget = max_width - prefix_w;
    let fitted = if show_cursor {
        tail_to_width(&content, val_budget)
    } else {
        truncate_to_width(&content, val_budget)
    };
    format!("{prefix}{fitted}")
}

fn render_auth_modal(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let Some(ref modal_state) = app.auth_modal else {
        return;
    };
    let qr_rows = if let AuthModal::QrLogin { login_url, .. } = modal_state {
        qr_render_lines(login_url)
    } else {
        Vec::new()
    };
    let qr_w = qr_rows.first().map_or(0, |row| display_width(row));
    let qr_h = qr_rows.len();
    let qr_fits = qr_w > 0
        && usize::from(area.width.saturating_sub(6)) >= qr_w
        && usize::from(area.height.saturating_sub(6)) >= qr_h;
    let desired_w = if qr_fits {
        u16::try_from(qr_w + 4).unwrap_or(u16::MAX).max(76)
    } else {
        76
    };
    let desired_h = if qr_fits {
        u16::try_from(qr_h + 8).unwrap_or(u16::MAX).max(15)
    } else {
        15
    };
    let step_hint = |idle: &'static str| {
        if app.auth_pending {
            "Waiting for Telegram…   Esc: Close"
        } else {
            idle
        }
    };
    let modal = centered_rect(area, desired_w, desired_h);
    frame.render_widget(Clear, modal);
    let inner_w = usize::from(modal.width.saturating_sub(2));
    let ns_tag = format!("[ns:{}]", app.active_namespace);

    let (title, mut body_lines): (String, Vec<Line<'static>>) = match modal_state {
        AuthModal::PhoneInput { phone } => (
            format!("Phone Login {ns_tag}"),
            vec![
                Line::from(Span::styled(
                    truncate_to_width(
                        "Enter phone number in international format (e.g. +15550100):",
                        inner_w,
                    ),
                    app.theme.base,
                )),
                Line::from(Span::styled(
                    format_input_field("> ", phone, true, inner_w),
                    app.theme.key_hint,
                )),
                Line::from(Span::styled(
                    truncate_to_width(step_hint("Enter: Send code   Esc: Cancel"), inner_w),
                    app.theme.muted,
                )),
            ],
        ),
        AuthModal::CodeInput { token, code } => (
            format!("Enter Login Code {ns_tag}"),
            vec![
                Line::from(Span::styled(
                    truncate_to_width(
                        &format!("Code sent to {}", sanitize_single_line(&token.phone)),
                        inner_w,
                    ),
                    app.theme.base,
                )),
                Line::from(Span::styled(
                    format_input_field("> ", code.as_str(), true, inner_w),
                    app.theme.key_hint,
                )),
                Line::from(Span::styled(
                    truncate_to_width(step_hint("Enter: Sign in   Esc: Cancel"), inner_w),
                    app.theme.muted,
                )),
            ],
        ),
        AuthModal::PasswordInput {
            challenge,
            password,
        } => {
            let hint = challenge.hint.as_deref().unwrap_or("none");
            let masked = "*".repeat(password.chars().count());
            (
                format!("2FA Password Required {ns_tag}"),
                vec![
                    Line::from(Span::styled(
                        truncate_to_width(
                            &format!("Password hint: {}", sanitize_single_line(hint)),
                            inner_w,
                        ),
                        app.theme.base,
                    )),
                    Line::from(Span::styled(
                        format_input_field("> ", &masked, true, inner_w),
                        app.theme.key_hint,
                    )),
                    Line::from(Span::styled(
                        truncate_to_width(
                            step_hint("Enter: Verify password   Esc: Cancel"),
                            inner_w,
                        ),
                        app.theme.muted,
                    )),
                ],
            )
        }
        AuthModal::QrLogin {
            login_url,
            expires_unix,
            status,
        } => {
            let mut lines = vec![Line::from(Span::styled(
                truncate_to_width(
                    &format!("Status: {}", sanitize_single_line(status)),
                    inner_w,
                ),
                app.theme.base,
            ))];
            if login_url.is_empty() {
                lines.push(Line::from(Span::styled(
                    truncate_to_width("URL: (pending)", inner_w),
                    app.theme.muted,
                )));
            } else if qr_fits {
                lines.extend(qr_rows.into_iter().map(|row| {
                    Line::from(Span::styled(
                        row,
                        Style::default().fg(Color::Black).bg(Color::White),
                    ))
                }));
            } else {
                for (idx, chunk) in wrap_to_width(login_url, inner_w.saturating_sub(5).max(1))
                    .into_iter()
                    .enumerate()
                {
                    let prefix = if idx == 0 { "URL: " } else { "     " };
                    lines.push(Line::from(Span::styled(
                        truncate_to_width(&format!("{prefix}{chunk}"), inner_w),
                        app.theme.key_hint,
                    )));
                }
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let remaining = i64::from(*expires_unix).saturating_sub(now).max(0);
            lines.push(Line::from(Span::styled(
                truncate_to_width(&format!("expires in {remaining}s"), inner_w),
                app.theme.base,
            )));
            let action_hint = if login_url.is_empty() {
                "Enter: Retry QR start   Esc: Cancel"
            } else {
                "Enter: Poll status   Esc: Cancel"
            };
            lines.push(Line::from(Span::styled(
                truncate_to_width(action_hint, inner_w),
                app.theme.muted,
            )));
            (format!("QR Login {ns_tag}"), lines)
        }
        AuthModal::ConfirmLogout { namespace } => (
            format!("Confirm Logout {ns_tag}"),
            vec![
                Line::from(Span::styled(
                    truncate_to_width(&format!("Log out '{namespace}'?"), inner_w),
                    app.theme.base,
                )),
                Line::from(Span::styled(
                    truncate_to_width("This revokes the session on Telegram's servers.", inner_w),
                    app.theme.base,
                )),
                Line::from(Span::styled(
                    truncate_to_width("y: confirm  Esc/n: cancel", inner_w),
                    app.theme.muted,
                )),
            ],
        ),
        AuthModal::TdataImport {
            path,
            passcode,
            editing_passcode,
            inspection,
            selected_account,
        } => {
            let masked = "*".repeat(passcode.chars().count());
            let path_line = format_input_field(
                if *editing_passcode {
                    "  Path (blank=auto): "
                } else {
                    "> Path (blank=auto): "
                },
                path,
                !*editing_passcode,
                inner_w,
            );
            let pass_line = format_input_field(
                if *editing_passcode {
                    "> Passcode: "
                } else {
                    "  Passcode: "
                },
                &masked,
                *editing_passcode,
                inner_w,
            );
            let mut lines = vec![
                Line::from(Span::styled(
                    path_line,
                    if *editing_passcode {
                        app.theme.base
                    } else {
                        app.theme.key_hint
                    },
                )),
                Line::from(Span::styled(
                    pass_line,
                    if *editing_passcode {
                        app.theme.key_hint
                    } else {
                        app.theme.base
                    },
                )),
            ];
            if let Some(insp) = inspection {
                lines.push(Line::from(Span::styled(
                    truncate_to_width(
                        &format!("Found {} account(s):", insp.accounts.len()),
                        inner_w,
                    ),
                    app.theme.base,
                )));
                for (idx, acc) in insp.accounts.iter().enumerate() {
                    let marker = if idx == *selected_account { "*" } else { " " };
                    lines.push(Line::from(Span::styled(
                        truncate_to_width(
                            &format!(
                                " {marker} idx={} uid={} dc={}",
                                acc.index, acc.user_id, acc.main_dc
                            ),
                            inner_w,
                        ),
                        if idx == *selected_account {
                            app.theme.selection
                        } else {
                            app.theme.base
                        },
                    )));
                }
            }
            lines.push(Line::from(Span::styled(
                truncate_to_width(
                    "Tab:Switch field  F2:Inspect  Enter:Import  Esc:Cancel",
                    inner_w,
                ),
                app.theme.muted,
            )));
            (format!("Import Telegram Desktop tdata {ns_tag}"), lines)
        }
    };

    if let Some(ref banner) = app.status
        && banner.is_error
    {
        let msg = format!("Error: {}", sanitize_single_line(&banner.message));
        for chunk in wrap_to_width(&msg, inner_w.max(1)) {
            body_lines.push(Line::from(Span::styled(chunk, app.theme.err)));
        }
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(app.theme.focused_border)
        .title(Span::styled(
            truncate_to_width(&title, inner_w),
            app.theme.title,
        ))
        .style(app.theme.modal_bg);

    frame.render_widget(Paragraph::new(body_lines).block(block), modal);
}

fn qr_render_lines(login_url: &str) -> Vec<String> {
    if login_url.is_empty() {
        return Vec::new();
    }
    let Ok(code) = QrCode::new(login_url.as_bytes()) else {
        return Vec::new();
    };
    code.render::<qrcode::render::unicode::Dense1x2>()
        .quiet_zone(true)
        .dark_color(qrcode::render::unicode::Dense1x2::Dark)
        .light_color(qrcode::render::unicode::Dense1x2::Light)
        .build()
        .lines()
        .map(ToString::to_string)
        .collect()
}

pub(crate) fn centered_rect(area: Rect, max_w: u16, max_h: u16) -> Rect {
    let w = area.width.min(max_w).max(area.width.min(12));
    let h = area.height.min(max_h).max(area.height.min(6));
    let x = area.x.saturating_add(area.width.saturating_sub(w) / 2);
    let y = area.y.saturating_add(area.height.saturating_sub(h) / 2);
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

pub(crate) fn make_block<'a>(
    app: &TuiApp,
    title: &str,
    inner_width: usize,
    focused: bool,
) -> Block<'a> {
    let border_style = if focused {
        app.theme.focused_border
    } else {
        app.theme.border
    };
    Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(Span::styled(
            truncate_to_width(title, inner_width),
            app.theme.title,
        ))
        .style(app.theme.base)
}

pub(crate) fn visible_window(
    selected: usize,
    total: usize,
    viewport_rows: usize,
) -> (usize, usize) {
    if total == 0 || viewport_rows == 0 {
        return (0, 0);
    }
    let clamped = selected.min(total - 1);
    let start = if clamped >= viewport_rows {
        clamped + 1 - viewport_rows
    } else {
        0
    };
    let end = (start + viewport_rows).min(total);
    (start, end)
}
