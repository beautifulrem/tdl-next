mod accounts;
mod auth_modal;
mod chats;
mod help;
mod history;
pub(crate) mod kit;
mod network;
mod queue;
mod transfers;
mod update;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

pub(crate) use auth_modal::qr_render_lines;
use auth_modal::render_auth_modal;
use help::render_help_overlay;

use crate::config::TuiView;
use crate::state::{ChatsPaneFocus, RenderHitboxes, TuiApp};
use crate::text::{
    display_width, format_rate, sanitize_single_line, tail_to_width, truncate_to_width,
};

/// Pure synchronous frame renderer for [`TuiApp`].
pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp) {
    if app.accounts.session_changed {
        app.hitboxes = RenderHitboxes::default();
        let mut lines = vec![Line::styled("Session changed", app.theme.accent)];
        if app.accounts.switching_from.is_some() {
            lines.push(Line::from("Reopening account…"));
        } else {
            lines.push(Line::from("Enter  Reopen account"));
            lines.push(Line::from("q      Quit"));
            if let Some(status) = &app.status {
                lines.push(Line::from(status.message.as_str()));
            }
        }
        frame.render_widget(Paragraph::new(lines), frame.area());
        app.fx.end_frame();
        return;
    }
    app.observe_for_effects();
    render_ui(frame, app);
    crate::fx::rim_light(frame.buffer_mut(), &app.theme);
    app.fx
        .render(frame.buffer_mut(), &app.theme, app.fx_regions);
    app.fx.end_frame();
}

fn render_ui(frame: &mut Frame<'_>, app: &mut TuiApp) {
    app.clamp_active_selection();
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

fn render_active_overlay(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect) {
    // Matches `input.rs` priority: auth modal, then the update dialog, then help.
    if app.auth.modal.is_some() {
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
        let counter = format!(" {}/{}", app.active_view.number(), TuiView::ALL.len());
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
        let action = if app.media_focused() {
            "search history"
        } else {
            "keep"
        };
        let hints = kit::key_hints(theme, &[("Enter", action), ("Esc", "clear")], width / 2);
        let budget = width.saturating_sub(hints.width() + 4);
        let query = tail_to_width(
            &format!("{}▏", sanitize_single_line(app.active_filter())),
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
    if !app.active_filter().is_empty() {
        left.spans.push(Span::styled("/", theme.key));
        left.spans.push(Span::styled(
            format!(
                "{}   ",
                truncate_to_width(&sanitize_single_line(app.active_filter()), 16)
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
            ("r", "resume download"),
            ("p", "pause"),
            ("x", "cancel"),
            ("Enter", "details"),
        ],
        TuiView::History => vec![("Enter", "details")],
        TuiView::Chats => match app.chats.focus {
            ChatsPaneFocus::ChatsList => vec![
                ("Enter", "open"),
                ("l", "media"),
                ("PgUp/PgDn", "page"),
                ("R", "reload"),
            ],
            ChatsPaneFocus::MediaList => vec![
                ("d", "download"),
                ("/", "search"),
                ("PgUp/PgDn", "page"),
                ("h", "chats"),
                ("R", "reload"),
            ],
        },
        TuiView::Network => vec![("R", "refresh")],
        TuiView::Accounts => {
            if app.active_account_authenticated() {
                vec![
                    ("Enter", "switch"),
                    ("c", "add account"),
                    ("Q", "add via QR"),
                    ("i", "import"),
                    ("L", "log out"),
                ]
            } else {
                vec![
                    ("Enter", "switch"),
                    ("c", "sign in"),
                    ("Q", "QR sign-in"),
                    ("i", "import"),
                    ("L", "log out"),
                ]
            }
        }
    };
    if app.active_view != TuiView::Accounts && !app.active_account_authenticated() {
        actions.insert(0, ("c", "sign in"));
    }
    if app.active_view != TuiView::Network && !app.media_focused() {
        actions.push(("/", "filter"));
    }
    actions.push(("Tab", "next view"));
    actions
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
