use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, Paragraph};

use crate::state::TuiApp;
use crate::text::{pad_to_width, sanitize_single_line, truncate_to_width};
use crate::ui::{make_block, visible_window};

pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect, compact_title: bool) {
    let show_settings = area.width >= 48 && area.height >= 14;
    let (list_area, settings_area) = if show_settings {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(5), Constraint::Length(6)])
            .split(area);
        (chunks[0], Some(chunks[1]))
    } else {
        (area, None)
    };

    let accounts = app.filtered_accounts();
    let title = if compact_title {
        if app.accounts_error.is_some() {
            format!("Accounts ({}) [!]", accounts.len())
        } else {
            format!("Accounts ({})", accounts.len())
        }
    } else if let Some(ref err) = app.accounts_error
        && settings_area.is_none()
    {
        format!(
            "Accounts ({}) — Error: {}",
            accounts.len(),
            sanitize_single_line(err)
        )
    } else {
        format!("Accounts & Namespaces ({}) [Enter:Switch]", accounts.len())
    };
    let inner_w = usize::from(list_area.width.saturating_sub(2));
    let inner_h = usize::from(list_area.height.saturating_sub(2));
    let block = make_block(app, &title, inner_w, true);

    if list_area.height < 3 || list_area.width < 4 {
        frame.render_widget(block, list_area);
        return;
    }

    let inner_rect = block.inner(list_area);

    if accounts.is_empty() {
        let (msg, style) = if let Some(ref err) = app.accounts_error {
            (
                truncate_to_width(
                    &format!("Account load error: {}", sanitize_single_line(err)),
                    inner_w,
                ),
                app.theme.err,
            )
        } else {
            (
                truncate_to_width("No accounts/namespaces configured.", inner_w),
                app.theme.muted,
            )
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, style))).block(block),
            list_area,
        );
        app.hitboxes.primary_list_area = Some(inner_rect);
    } else {
        let (start, end) = visible_window(app.accounts_selected, accounts.len(), inner_h);

        let rows: Vec<ListItem<'static>> = accounts[start..end]
            .iter()
            .enumerate()
            .map(|(rel_idx, acc)| {
                let idx = start + rel_idx;
                let selected = idx == app.accounts_selected;
                let is_active = acc.namespace == app.active_namespace;
                let marker = if is_active { "*" } else { " " };
                let auth_tag = if acc.authenticated { "auth" } else { "idle" };
                let uname = acc
                    .username
                    .as_deref()
                    .map(|u| format!("@{u}"))
                    .unwrap_or_else(|| "-".to_string());
                let uid = acc
                    .user_id
                    .map_or_else(|| "-".to_string(), |u| u.to_string());

                let raw = if inner_w >= 64 {
                    format!(
                        "{marker} {} [{}] uid:{} {} dc:{} ({})",
                        pad_to_width(acc.namespace.as_str(), 14),
                        auth_tag,
                        pad_to_width(&uid, 10),
                        pad_to_width(&uname, 14),
                        acc.home_dc,
                        sanitize_single_line(&acc.app_kind),
                    )
                } else {
                    format!("{marker} {} [{auth_tag}]", acc.namespace)
                };

                let fitted = pad_to_width(&raw, inner_w);
                let style = if selected {
                    app.theme.selection
                } else if is_active {
                    app.theme.ok
                } else {
                    app.theme.base
                };
                ListItem::new(Line::from(Span::styled(fitted, style)))
            })
            .collect();

        frame.render_widget(List::new(rows).block(block), list_area);
        app.hitboxes.primary_list_area = Some(inner_rect);
        app.hitboxes.primary_list_offset = start;
    }

    if let Some(s_area) = settings_area {
        let s_inner_w = usize::from(s_area.width.saturating_sub(2));
        let s_block = make_block(app, "Settings & Auth Actions", s_inner_w, false);
        let dl_dir = sanitize_single_line(&app.config.download_dir.display().to_string());
        let second_line = if let Some(ref err) = app.accounts_error {
            Line::from(Span::styled(
                truncate_to_width(
                    &format!("Account load error: {}", sanitize_single_line(err)),
                    s_inner_w,
                ),
                app.theme.err,
            ))
        } else {
            let doc_line = if let Some(ref doc) = app.doctor_report {
                format!(
                    "Engine: threads={} limit={} pool={} part_size={}KiB",
                    doc.config.threads,
                    doc.config.limit,
                    doc.config.pool_size,
                    doc.config.part_size / 1024
                )
            } else {
                format!(
                    "Active ns: {} | history_limit={} | tick={}ms",
                    app.active_namespace,
                    app.config.history_limit,
                    app.config.tick_rate.as_millis()
                )
            };
            Line::from(Span::styled(
                truncate_to_width(&doc_line, s_inner_w),
                app.theme.base,
            ))
        };
        let lines = vec![
            Line::from(Span::styled(
                truncate_to_width(
                    &format!(
                        "Theme: {} ([t] cycle) | Mouse: {} | Download dir: {}",
                        app.theme.color_mode.label(),
                        app.config.mouse_enabled,
                        dl_dir
                    ),
                    s_inner_w,
                ),
                app.theme.base,
            )),
            second_line,
            Line::from(Span::styled(
                truncate_to_width(
                    "Actions: [c] Phone Login  [Q] QR Login  [i] Import tdata  [L] Logout",
                    s_inner_w,
                ),
                app.theme.key_hint,
            )),
            Line::from(Span::styled(
                truncate_to_width(
                    "Switch namespace: [j/k] select + [Enter] activate",
                    s_inner_w,
                ),
                app.theme.muted,
            )),
        ];
        frame.render_widget(Paragraph::new(lines).block(s_block), s_area);
    }
}
