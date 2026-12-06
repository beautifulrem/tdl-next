pub mod accounts;
pub mod chats;
pub mod history;
pub(crate) mod kit;
pub mod network;
pub mod queue;
pub mod transfers;
mod update;

use qrcode::QrCode;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

use crate::config::TuiView;
use crate::state::{AuthModal, ChatsPaneFocus, RenderHitboxes, TuiApp};
use crate::text::{
    display_width, format_rate, sanitize_single_line, tail_to_width, truncate_to_width,
    wrap_to_width,
};

/// Pure synchronous frame renderer for [`TuiApp`].
pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp) {
    app.observe_for_effects();
    render_ui(frame, app);
    crate::fx::rim_light(frame.buffer_mut(), &app.theme);
    app.fx
        .render(frame.buffer_mut(), &app.theme, app.fx_regions);
    app.fx.end_frame();
}

fn render_ui(frame: &mut Frame<'_>, app: &mut TuiApp) {
    app.clamp_selections();
    let area = frame.area();
    app.hitboxes = RenderHitboxes::default();
    app.fx_regions = crate::fx::Regions {
        body: area,
        ..Default::default()
    };

    if area.width < 4 || area.height < 3 {
        let minimal = truncate_to_width(app.active_view.title(), usize::from(area.width));
        frame.render_widget(Paragraph::new(minimal).style(app.theme.accent), area);
        return;
    }

    // Ultra-narrow (< 30 cols): single bordered pane with view title in border, plus filter bar if active.
    if area.width < 30 {
        if app.filter_active && area.height >= 4 {
            let chunks = Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).split(area);
            render_active_view(frame, app, chunks[0]);
            render_footer(frame, app, chunks[1]);
        } else {
            render_active_view(frame, app, area);
        }
        render_active_overlay(frame, app, area);
        return;
    }

    let show_footer = area.height >= 14 || app.filter_active;
    // The update banner takes a row only where the footer has room to spare.
    let show_banner = area.height >= 14 && update::banner_state(app).is_some();
    let mut constraints = vec![Constraint::Length(1), Constraint::Min(3)];
    if show_banner {
        constraints.push(Constraint::Length(1));
    }
    if show_footer {
        constraints.push(Constraint::Length(1));
    }

    let chunks = Layout::vertical(constraints).split(area);

    render_header(frame, app, chunks[0]);
    render_active_view(frame, app, chunks[1]);
    app.fx_regions.body = chunks[1];
    let mut next = 2;
    if show_banner {
        update::render_banner(frame, app, chunks[next]);
        next += 1;
    }
    if show_footer && chunks.len() > next {
        render_footer(frame, app, chunks[next]);
        app.fx_regions.footer = (chunks[next].height > 0).then_some(chunks[next]);
    }

    render_active_overlay(frame, app, area);
}

fn render_active_overlay(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    // Matches `input.rs` priority: auth modal, then the update dialog, then help.
    if app.auth_modal.is_some() {
        render_auth_modal(frame, app, area);
    } else if app.show_update {
        update::render_dialog(frame, app, area);
    } else if app.show_help {
        render_help_overlay(frame, app, area);
    }
}

fn render_header(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }
    let theme = &app.theme;
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;

    // Wide terminals lead with the gradient wordmark.
    if width >= 112 {
        let word = tdl_core::brand::WORDMARK;
        spans.push(Span::raw(" "));
        for (i, ch) in word.chars().enumerate() {
            let t = i as f32 / (word.len() - 1) as f32;
            spans.push(Span::styled(
                ch.to_string(),
                theme.ink(t).add_modifier(Modifier::BOLD),
            ));
        }
        spans.push(Span::styled("  │ ", theme.muted));
        app.fx_regions.brand = Some(Rect {
            x: area.x + 1,
            y: area.y,
            width: 8,
            height: 1,
        });
        used = 13;
    }

    if width >= 72 {
        for view in TuiView::ALL {
            let label = format!(" {} {} ", view.number(), view.title());
            let w = display_width(&label);
            if used + w > width {
                break;
            }
            let rect = Rect {
                x: area.x + u16::try_from(used).unwrap_or(u16::MAX),
                y: area.y,
                width: u16::try_from(w).unwrap_or(u16::MAX),
                height: 1,
            };
            app.hitboxes.header_tabs[view.index()] = Some((rect, view));
            if view == app.active_view {
                spans.push(Span::styled(label, theme.active_tab));
            } else {
                spans.push(Span::styled(format!(" {}", view.number()), theme.muted));
                spans.push(Span::styled(format!(" {} ", view.title()), theme.base));
            }
            used += w;
        }
    } else {
        let label = format!(" {} ", app.active_view.title());
        let counter = format!(" {}/6", app.active_view.number());
        used = display_width(&label) + display_width(&counter);
        spans.push(Span::styled(label, theme.active_tab));
        spans.push(Span::styled(counter, theme.muted));
    }

    // Right side: live speed (dropped first) and the namespace.
    let ns = format!("ns:{} ", app.active_namespace);
    let speed = app.total_speed();
    let speed_text = (speed > 0).then(|| format!("↓ {}   ", format_rate(speed)));
    let room = width.saturating_sub(used + 2);
    let ns_fit = truncate_to_width(&ns, room);
    let speed_text = speed_text.filter(|s| display_width(s) + display_width(&ns_fit) <= room);
    let right_w = speed_text.as_deref().map_or(0, display_width) + display_width(&ns_fit);
    if !ns_fit.is_empty() {
        spans.push(Span::raw(" ".repeat(width.saturating_sub(used + right_w))));
        if let Some(s) = speed_text {
            spans.push(Span::styled(s, theme.accent));
        }
        let (label, name) = ns_fit.split_at(ns_fit.find(':').map_or(0, |i| i + 1));
        spans.push(Span::styled(label.to_string(), theme.muted));
        spans.push(Span::styled(name.to_string(), theme.title));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Draws the active view and records the clickable rows of its list.
fn render_active_view(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect) {
    let draw = match app.active_view {
        TuiView::Transfers => transfers::draw,
        TuiView::Queue => queue::draw,
        TuiView::History => history::draw,
        TuiView::Network => network::draw,
        TuiView::Accounts => accounts::draw,
        // Two panes, each with its own rows.
        TuiView::Chats => return chats::render(frame, app, area),
    };
    let (rows, offset) = draw(frame, app, area);
    app.hitboxes.primary_list_area = rows;
    app.hitboxes.primary_list_offset = offset;
}

fn render_footer(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }
    let theme = &app.theme;

    if app.filter_active {
        let hints = kit::key_hints(theme, &[("Enter", "keep"), ("Esc", "clear")], width / 2);
        let budget = width.saturating_sub(hints.width() + 4);
        let query = tail_to_width(
            &format!("{}▏", sanitize_single_line(&app.filter_query)),
            budget.saturating_sub(2),
        );
        let pad = width.saturating_sub(2 + display_width(&query) + hints.width());
        let mut spans = vec![
            Span::styled("/ ", theme.key),
            Span::styled(query, theme.base),
            Span::raw(" ".repeat(pad)),
        ];
        spans.extend(hints.spans);
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }

    let help = kit::key_hints(theme, &[("?", "help")], width);
    // A kept filter stays visible next to toasts so the list size makes sense.
    let mut left = Line::default();
    if !app.filter_query.is_empty() {
        left.spans.push(Span::styled("/", theme.key));
        left.spans.push(Span::styled(
            format!(
                "{}   ",
                truncate_to_width(&sanitize_single_line(&app.filter_query), 16)
            ),
            theme.base,
        ));
    }
    let budget = width.saturating_sub(left.width() + help.width() + 3);
    if let Some(banner) = app.status.as_ref() {
        let (icon, style) = if banner.is_error {
            ("✗ ", theme.err)
        } else {
            ("✓ ", theme.ok)
        };
        left.spans.push(Span::styled(icon, style));
        left.spans.push(Span::styled(
            truncate_to_width(
                &sanitize_single_line(&banner.message),
                budget.saturating_sub(2),
            ),
            if banner.is_error {
                theme.err
            } else {
                theme.base
            },
        ));
    } else {
        left.spans
            .extend(kit::key_hints(theme, &view_actions(app), budget).spans);
    }
    let pad = width.saturating_sub(left.width() + help.width());
    let mut spans = left.spans;
    spans.push(Span::raw(" ".repeat(pad)));
    spans.extend(help.spans);
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The keys that act on the current view, most useful first.
fn view_actions(app: &TuiApp) -> Vec<(&'static str, &'static str)> {
    let mut actions: Vec<(&str, &str)> = match app.active_view {
        TuiView::Transfers => vec![("p", "pause"), ("x", "cancel"), ("Enter", "details")],
        TuiView::Queue => vec![
            ("r", "resume"),
            ("p", "pause"),
            ("x", "cancel"),
            ("Enter", "details"),
        ],
        TuiView::History => vec![("Enter", "details")],
        TuiView::Chats => match app.chats_focus {
            ChatsPaneFocus::ChatsList => vec![("Enter", "open"), ("l", "media"), ("R", "reload")],
            ChatsPaneFocus::MediaList => vec![("d", "download"), ("h", "chats")],
        },
        TuiView::Network => vec![("R", "refresh")],
        TuiView::Accounts => vec![
            ("Enter", "switch"),
            ("c", "sign in"),
            ("Q", "QR sign-in"),
            ("i", "import"),
            ("L", "log out"),
        ],
    };
    if app.active_view != TuiView::Accounts && !app.active_account_authenticated() {
        actions.insert(0, ("c", "sign in"));
    }
    if app.active_view != TuiView::Network {
        actions.push(("/", "filter"));
    }
    actions.push(("Tab", "next view"));
    actions
}

type HelpSection = (&'static str, &'static [(&'static str, &'static str)]);

// Exit keys come first: a short terminal clips the bottom of the overlay.
const HELP_LEFT: [HelpSection; 2] = [
    (
        "General",
        &[
            ("? Esc", "close Help"),
            ("q", "Quit"),
            ("t", "colors on/off"),
            ("Ctrl+L", "redraw"),
        ],
    ),
    (
        "Move around",
        &[
            ("1-6 Tab", "switch view"),
            ("j k ↑ ↓", "move selection"),
            ("g G", "top / bottom"),
            ("/", "filter this view"),
            ("Enter", "details / open"),
        ],
    ),
];
const HELP_RIGHT: [HelpSection; 3] = [
    (
        "Transfers & Queue",
        &[("p r x", "pause / resume / cancel"), ("R", "refresh now")],
    ),
    (
        "Chats",
        &[("h l ← →", "chats / media pane"), ("d", "download file")],
    ),
    (
        "Accounts",
        &[
            ("Enter", "switch account"),
            ("c Q", "sign in / with QR (any view)"),
            ("i", "import Telegram Desktop (any view)"),
            ("L", "log out"),
        ],
    ),
];

fn help_lines(app: &TuiApp, sections: &[HelpSection]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (idx, (title, keys)) in sections.iter().enumerate() {
        if idx > 0 {
            lines.push(Line::default());
        }
        lines.push(Line::styled(*title, app.theme.title));
        for (key, label) in *keys {
            lines.push(Line::from(vec![
                Span::styled(format!("  {key:<9}"), app.theme.key),
                Span::styled(*label, app.theme.base),
            ]));
        }
    }
    lines
}

fn render_help_overlay(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let left = help_lines(app, &HELP_LEFT);
    let right = help_lines(app, &HELP_RIGHT);
    let two_columns = area.width >= 76;
    let (w, h) = if two_columns {
        (74, left.len().max(right.len()) + 2)
    } else {
        (40, left.len() + right.len() + 3)
    };
    let modal = centered_rect(area, w, u16::try_from(h).unwrap_or(u16::MAX));
    frame.render_widget(Clear, modal);
    let block = kit::panel(&app.theme, "Keyboard", None, true, modal.width)
        .title_bottom(kit::key_hints(&app.theme, &[("Esc", "close")], 12).right_aligned());
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if two_columns {
        let [l, r] = Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
            .areas(inner);
        frame.render_widget(Paragraph::new(left), l);
        frame.render_widget(Paragraph::new(right), r);
    } else {
        let mut lines = left;
        lines.push(Line::default());
        lines.extend(right);
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

/// An input row: `› value▏` when focused, a dim label otherwise.
fn input_line(
    app: &TuiApp,
    label: &str,
    value: &str,
    focused: bool,
    width: usize,
) -> Line<'static> {
    let theme = &app.theme;
    let marker = if focused { "› " } else { "  " };
    let head = format!("{marker}{label}");
    let budget = width.saturating_sub(display_width(&head));
    let value = sanitize_single_line(value);
    let value = if focused {
        tail_to_width(&format!("{value}▏"), budget)
    } else {
        truncate_to_width(&value, budget)
    };
    Line::from(vec![
        Span::styled(marker, theme.key),
        Span::styled(label.to_string(), theme.muted),
        Span::styled(value, if focused { theme.title } else { theme.base }),
    ])
}

fn render_auth_modal(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let Some(ref modal_state) = app.auth_modal else {
        return;
    };
    let theme = &app.theme;
    let qr_rows = if let AuthModal::QrLogin { login_url, .. } = modal_state {
        qr_render_lines(login_url)
    } else {
        Vec::new()
    };
    let qr_w = qr_rows.first().map_or(0, |row| display_width(row));
    let qr_fits = qr_w > 0
        && usize::from(area.width.saturating_sub(6)) >= qr_w
        && usize::from(area.height.saturating_sub(8)) >= qr_rows.len();
    let modal_w = if qr_fits { (qr_w + 4).max(60) } else { 60 };
    let modal_w = u16::try_from(modal_w).unwrap_or(u16::MAX).min(area.width);
    // Border plus one column of padding on each side.
    let w = usize::from(modal_w.saturating_sub(4)).max(1);
    let text = |s: &str, style| Line::styled(truncate_to_width(s, w), style);
    let ns = sanitize_single_line(app.active_namespace.as_str());

    let (title, mut lines, hints): (&str, Vec<Line<'static>>, &[(&str, &str)]) = match modal_state {
        AuthModal::PhoneInput { phone } => (
            "Sign in",
            vec![
                text("Your phone number, with the country code.", theme.base),
                Line::default(),
                input_line(app, "", phone, true, w),
                text("e.g. +15550100", theme.muted),
            ],
            &[("Enter", "send code"), ("Esc", "cancel")],
        ),
        AuthModal::CodeInput { token, code } => (
            "Login code",
            vec![
                text(
                    &format!(
                        "Telegram sent a code to {}.",
                        sanitize_single_line(&token.phone)
                    ),
                    theme.base,
                ),
                Line::default(),
                input_line(app, "", code, true, w),
            ],
            &[("Enter", "sign in"), ("Esc", "cancel")],
        ),
        AuthModal::PasswordInput {
            challenge,
            password,
        } => {
            let mut lines = vec![text("This account has two-step verification.", theme.base)];
            if let Some(hint) = challenge.hint.as_deref() {
                lines.push(text(
                    &format!("Hint: {}", sanitize_single_line(hint)),
                    theme.muted,
                ));
            }
            lines.push(Line::default());
            lines.push(input_line(
                app,
                "",
                &"•".repeat(password.chars().count()),
                true,
                w,
            ));
            ("Password", lines, &[("Enter", "verify"), ("Esc", "cancel")])
        }
        AuthModal::QrLogin {
            login_url,
            expires_unix,
            status,
        } => {
            let mut lines = vec![text(&sanitize_single_line(status), theme.base)];
            if login_url.is_empty() {
                lines.push(text("Waiting for a QR code…", theme.muted));
            } else if qr_fits {
                let qr = if theme.color_mode == crate::config::TuiColorMode::Mono {
                    Style::default()
                } else {
                    Style::default().fg(Color::Black).bg(Color::White)
                };
                lines.extend(
                    qr_rows
                        .into_iter()
                        .map(|row| Line::styled(row, qr).centered()),
                );
                lines.push(text(
                    "Telegram › Settings › Devices › Link Desktop Device",
                    theme.muted,
                ));
            } else {
                lines.extend(
                    wrap_to_width(login_url, w)
                        .into_iter()
                        .map(|chunk| Line::styled(chunk, theme.key)),
                );
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let remaining = i64::from(*expires_unix).saturating_sub(now).max(0);
            if !login_url.is_empty() {
                lines.push(text(&format!("expires in {remaining}s"), theme.muted));
            }
            let hints: &[(&str, &str)] = if login_url.is_empty() {
                &[("Enter", "retry"), ("Esc", "cancel")]
            } else {
                &[("Enter", "check now"), ("Esc", "cancel")]
            };
            ("Scan to sign in", lines, hints)
        }
        AuthModal::ConfirmLogout { namespace } => (
            "Log out",
            vec![
                text(&format!("Log out of {namespace}?"), theme.title),
                text("This ends the session on Telegram's servers.", theme.base),
            ],
            &[("y", "log out"), ("n Esc", "keep")],
        ),
        AuthModal::TdataImport {
            path,
            passcode,
            editing_passcode,
            inspection,
            selected_account,
        } => {
            let mut lines = vec![
                input_line(app, "Folder    ", path, !*editing_passcode, w),
                input_line(
                    app,
                    "Passcode  ",
                    &"•".repeat(passcode.chars().count()),
                    *editing_passcode,
                    w,
                ),
            ];
            if path.is_empty() && !*editing_passcode {
                lines.push(text(
                    "Leave the folder blank to find it automatically.",
                    theme.muted,
                ));
            }
            if let Some(insp) = inspection {
                lines.push(Line::default());
                for (idx, acc) in insp.accounts.iter().enumerate() {
                    let picked = idx == *selected_account;
                    lines.push(Line::from(vec![
                        Span::styled(if picked { "● " } else { "○ " }, theme.accent),
                        Span::styled(
                            truncate_to_width(
                                &format!(
                                    "account {} · user {} · DC {}",
                                    acc.index, acc.user_id, acc.main_dc
                                ),
                                w.saturating_sub(2),
                            ),
                            if picked { theme.title } else { theme.base },
                        ),
                    ]));
                }
            }
            (
                "Import Telegram Desktop",
                lines,
                &[
                    ("Tab", "field"),
                    ("F2", "inspect"),
                    ("Enter", "import"),
                    ("Esc", "cancel"),
                ],
            )
        }
    };

    if let Some(banner) = app.status.as_ref().filter(|b| b.is_error) {
        lines.push(Line::default());
        lines.extend(
            wrap_to_width(&format!("✗ {}", sanitize_single_line(&banner.message)), w)
                .into_iter()
                .map(|chunk| Line::styled(chunk, theme.err)),
        );
    }
    lines.push(Line::default());
    lines.push(if app.auth_pending {
        Line::from(vec![
            Span::styled(
                format!("{} ", tdl_core::brand::spinner(app.ticks)),
                theme.accent,
            ),
            Span::styled("Waiting for Telegram…   ", theme.muted),
            Span::styled("Esc", theme.key),
            Span::styled(" close", theme.muted),
        ])
    } else {
        kit::key_hints(theme, hints, w)
    });
    // Short terminals drop the spacer rows first so errors and hints stay visible.
    let room = usize::from(area.height.saturating_sub(2));
    while lines.len() > room {
        let Some(pos) = lines.iter().position(|l| l.width() == 0) else {
            break;
        };
        lines.remove(pos);
    }

    let modal_h = u16::try_from(lines.len() + 2).unwrap_or(u16::MAX);
    let modal = centered_rect(area, modal_w, modal_h);
    frame.render_widget(Clear, modal);
    let block = kit::panel(theme, title, None, true, modal.width)
        .title(Line::styled(format!(" {ns} "), theme.muted).right_aligned());
    frame.render_widget(Paragraph::new(lines).block(block), modal);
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
