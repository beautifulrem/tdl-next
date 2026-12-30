use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use tdl_core::format_binary_bytes;

use crate::state::{ChatEntry, ChatsPaneFocus, TuiApp, message_media_name};
use crate::text::{sanitize_single_line, truncate_to_width};
use crate::ui::kit::{self, Align};

pub(super) fn render(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect) {
    let dialogs = app.filtered_dialogs();
    let (chats_area, media_area) = if area.width < 30 {
        match app.chats.focus {
            ChatsPaneFocus::ChatsList => (Some(area), None),
            ChatsPaneFocus::MediaList => (None, Some(area)),
        }
    } else if area.width >= 72 {
        let [a, b] = Layout::horizontal([Constraint::Fill(2), Constraint::Fill(3)])
            .spacing(kit::JOIN)
            .areas(area);
        (Some(a), Some(b))
    } else {
        let [a, b] = Layout::vertical([Constraint::Fill(9), Constraint::Fill(11)])
            .spacing(kit::JOIN)
            .areas(area);
        (Some(a), Some(b))
    };
    let chat_draw = chats_area.map(|a| draw_chats(frame, app, a, &dialogs));
    let media_draw = media_area.map(|b| draw_media(frame, app, b, &dialogs));
    let pending = dialogs
        .get(app.chats.selected)
        .is_some_and(|entry| app.scanning_media(entry));
    if let Some((rows, offset)) = chat_draw {
        app.chats.top = offset;
        app.hitboxes.primary_list_area = rows;
        app.hitboxes.primary_list_offset = offset;
    }
    if let Some((rows, offset)) = media_draw {
        // Keep a pending PageDown's destination until the new rows arrive.
        if !pending {
            app.chats.media_top = offset;
        }
        app.hitboxes.secondary_list_area = rows;
        app.hitboxes.secondary_list_offset = offset;
    }
    if let (Some(a), Some(_)) = (chats_area, media_area)
        && app.chats.focus == ChatsPaneFocus::ChatsList
    {
        kit::outline(frame.buffer_mut(), a, &app.theme);
    }
}

fn chat_kind(entry: &ChatEntry) -> &'static str {
    if entry.dialog.is_forum {
        "forum"
    } else if entry.dialog.is_broadcast {
        "channel"
    } else if entry.dialog.is_megagroup {
        "group"
    } else {
        "chat"
    }
}

fn draw_chats(
    frame: &mut Frame<'_>,
    app: &TuiApp,
    area: Rect,
    dialogs: &[&ChatEntry],
) -> (Option<Rect>, usize) {
    let theme = &app.theme;
    let focused = app.chats.focus == ChatsPaneFocus::ChatsList;
    let title = if app.chats.dialogs_error.is_some() && !dialogs.is_empty() {
        "Chats [!]"
    } else {
        "Chats"
    };
    let Some(inner) = kit::render_panel(frame, theme, area, title, Some(dialogs.len()), focused)
    else {
        return (None, 0);
    };
    let w = usize::from(inner.width);

    if dialogs.is_empty() {
        let (headline, hint) = if app.chats.dialogs_loading {
            (
                format!("{} Loading chats…", tdl_core::brand::spinner(app.ticks)),
                Line::default(),
            )
        } else if let Some(err) = &app.chats.dialogs_error {
            let detail = Line::styled(truncate_to_width(&sanitize_single_line(err), w), theme.err)
                .centered();
            let hint = kit::key_hints(theme, &[("R", "reload")], w).centered();
            kit::empty_state_with_detail(
                frame,
                inner,
                &app.fx,
                theme,
                "Can't reach Telegram.",
                detail,
                hint,
            );
            return (Some(inner), 0);
        } else if !app.filter_query.trim().is_empty() {
            let clear = if focused {
                ("Esc", "clear filter")
            } else {
                ("h", "focus chats")
            };
            kit::filtered_empty_state(frame, inner, &app.fx, theme, "No matching chats.", clear);
            return (Some(inner), 0);
        } else {
            (
                "No chats found.".to_string(),
                kit::key_hints(theme, &[("R", "reload")], w).centered(),
            )
        };
        kit::empty_state(frame, inner, &app.fx, theme, &headline, hint);
        return (Some(inner), 0);
    }

    let kind_w = if w >= 34 { 7 } else { 0 };
    let fixed: &[usize] = if kind_w > 0 { &[kind_w] } else { &[] };
    let name_w = kit::flex_width(w, fixed);
    let (rows, start) = kit::render_list(
        frame,
        inner,
        app.chats.selected,
        app.chats.top,
        Some(if focused { theme.selection } else { theme.key }),
        dialogs.iter().copied(),
        |entry| {
            let title = sanitize_single_line(&entry.dialog.title);
            let handle = entry
                .dialog
                .username
                .as_deref()
                .map(|u| format!(" @{}", sanitize_single_line(u)))
                .unwrap_or_default();
            let title_w = crate::text::display_width(&title).min(name_w);
            let mut spans = kit::row(&[(&title, title_w, Align::Left, theme.base)]).spans;
            let rest = name_w - title_w;
            let fitted_handle = truncate_to_width(&handle, rest);
            let pad = " ".repeat(rest.saturating_sub(crate::text::display_width(&fitted_handle)));
            spans.push(Span::styled(format!("{fitted_handle}{pad}"), theme.muted));
            if kind_w > 0 {
                spans.push(Span::raw("  "));
                spans.extend(
                    kit::row(&[(chat_kind(entry), kind_w, Align::Right, theme.muted)]).spans,
                );
            }
            Line::from(spans)
        },
    );
    (Some(rows), start)
}

fn media_empty_state(
    entry: Option<&ChatEntry>,
    focused: bool,
    ticks: u64,
    w: usize,
    theme: &crate::theme::TuiTheme,
) -> Option<(String, Line<'static>)> {
    let Some(entry) = entry else {
        let hint = kit::key_hints(theme, &[("Enter", "open the selected chat")], w).centered();
        return Some(("Pick a chat to see its files.".to_string(), hint));
    };
    if entry.loading_before.is_some() && !entry.loaded {
        let headline = format!("{} Loading messages…", tdl_core::brand::spinner(ticks));
        return Some((headline, Line::default()));
    }
    if let Some(err) = &entry.error
        && !entry.loaded
    {
        let hint =
            Line::styled(truncate_to_width(&sanitize_single_line(err), w), theme.err).centered();
        return Some(("Couldn't load this chat.".to_string(), hint));
    }
    if !entry.loaded {
        let load_key = if focused { "R" } else { "Enter" };
        let hint = kit::key_hints(theme, &[(load_key, "load messages")], w).centered();
        return Some(("Not loaded yet.".to_string(), hint));
    }
    None
}

fn draw_media(
    frame: &mut Frame<'_>,
    app: &TuiApp,
    area: Rect,
    dialogs: &[&ChatEntry],
) -> (Option<Rect>, usize) {
    let theme = &app.theme;
    let focused = app.chats.focus == ChatsPaneFocus::MediaList;
    let entry = dialogs.get(app.chats.selected).copied();
    let title = entry.map_or_else(
        || "Media".to_string(),
        |e| format!("Media · {}", sanitize_single_line(&e.dialog.title)),
    );
    let count = entry
        .filter(|e| e.loaded)
        .map(|e| app.filtered_media(e).len());
    let Some(inner) = kit::render_panel(frame, theme, area, &title, count, focused) else {
        return (None, 0);
    };
    let w = usize::from(inner.width);

    if let Some((headline, hint)) = media_empty_state(entry, focused, app.ticks, w, theme) {
        kit::empty_state(frame, inner, &app.fx, theme, &headline, hint);
        return (None, 0);
    }
    let Some(entry) = entry else {
        return (None, 0);
    };

    let fetching = entry.loading_before.is_some() || app.scanning_media(entry);
    let filtered = !app.chats.media_filter_query.trim().is_empty();
    let list_area = draw_media_status(frame, app, inner, entry, fetching, filtered);

    let media = app.filtered_media(entry);
    if media.len() == 0 {
        draw_empty_media(frame, app, list_area, entry, fetching, filtered, focused);
        return (Some(list_area), 0);
    }

    // Pages and their matching rows are in descending message ID order.
    let id_w = media
        .clone()
        .next()
        .map_or(2, |m| m.id.to_string().len() + 1);
    let wide = w >= 40;
    let fixed: &[usize] = if wide { &[id_w, 9] } else { &[id_w] };
    let name_w = kit::flex_width(w, fixed);
    let (rows, start) = kit::render_list(
        frame,
        list_area,
        app.chats.media_selected,
        app.chats.media_top,
        focused.then_some(theme.selection),
        media,
        |msg| {
            let id = format!("#{}", msg.id);
            let name = message_media_name(msg);
            let size = wide.then(|| {
                msg.media
                    .as_ref()
                    .and_then(|m| m.size)
                    .map_or_else(|| "?".to_string(), format_binary_bytes)
            });
            kit::row(&[
                (&id, id_w, Align::Right, theme.muted),
                (&name, name_w, Align::Left, theme.base),
                (
                    size.as_deref().unwrap_or(""),
                    if wide { 9 } else { 0 },
                    Align::Right,
                    theme.muted,
                ),
            ])
        },
    );
    (Some(rows), start)
}

fn draw_media_status(
    frame: &mut Frame<'_>,
    app: &TuiApp,
    inner: Rect,
    entry: &ChatEntry,
    fetching: bool,
    filtered: bool,
) -> Rect {
    let theme = &app.theme;
    let w = usize::from(inner.width);
    let mut list_area = inner;
    if !entry.topics.is_empty() && inner.height >= 4 {
        let topics = entry
            .topics
            .iter()
            .map(|t| sanitize_single_line(&t.title))
            .collect::<Vec<_>>()
            .join(" · ");
        let line = Line::from(vec![
            Span::styled("Topics ", theme.muted),
            Span::styled(
                truncate_to_width(&topics, w.saturating_sub(7)),
                theme.accent,
            ),
        ]);
        frame.render_widget(Paragraph::new(line), Rect { height: 1, ..inner });
        list_area.y += 1;
        list_area.height -= 1;
    }
    let (status, style) = if entry.loading_before == Some(0) {
        (
            format!(
                "{} Refreshing messages…",
                tdl_core::brand::spinner(app.ticks)
            ),
            theme.accent,
        )
    } else if let Some(error) = &entry.error {
        (
            format!("↓ retry · {}", sanitize_single_line(error)),
            theme.err,
        )
    } else if fetching {
        let action = if filtered {
            "Searching history"
        } else {
            "Loading older messages"
        };
        (
            format!(
                "{} {action}… · {} checked · Esc stop",
                tdl_core::brand::spinner(app.ticks),
                entry.scanned
            ),
            theme.accent,
        )
    } else if entry.next_before.is_some() {
        (
            format!("↓ more · {} messages checked", entry.scanned),
            theme.muted,
        )
    } else {
        (
            format!("End of history · {} messages checked", entry.scanned),
            theme.muted,
        )
    };
    if list_area.height >= 2 {
        list_area.height -= 1;
        let footer = Rect {
            y: list_area.bottom(),
            height: 1,
            ..list_area
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(&status, w)).style(style),
            footer,
        );
    }
    list_area
}
fn draw_empty_media(
    frame: &mut Frame<'_>,
    app: &TuiApp,
    list_area: Rect,
    entry: &ChatEntry,
    fetching: bool,
    filtered: bool,
    focused: bool,
) {
    let theme = &app.theme;
    let w = usize::from(list_area.width);
    if fetching || entry.error.is_some() {
        let headline = if fetching {
            "Looking for files…"
        } else {
            "Couldn't load older messages."
        };
        kit::empty_state(frame, list_area, &app.fx, theme, headline, Line::default());
        return;
    }
    if filtered {
        let clear = if focused {
            ("Esc", "clear filter")
        } else {
            ("l", "focus files")
        };
        let hint = kit::key_hints(theme, &[clear], w).centered();
        let headline = if entry.next_before.is_some() {
            "No matches in loaded files."
        } else {
            "No matching files."
        };
        kit::empty_state(frame, list_area, &app.fx, theme, headline, hint);
        return;
    }
    let headline = format!("No files in the last {} messages.", entry.scanned);
    let reload_key = if focused { "R" } else { "Enter" };
    let hint = kit::key_hints(theme, &[(reload_key, "reload")], w).centered();
    kit::empty_state(frame, list_area, &app.fx, theme, &headline, hint);
}

#[cfg(test)]
mod tests {
    use tdl_protocol::{DialogSummary, PeerIdKind, PeerRefData};

    use super::*;
    use crate::config::TuiColorMode;
    use crate::theme::TuiTheme;

    #[test]
    fn unloaded_media_hint_matches_active_pane_focus() {
        let theme = TuiTheme::from_mode(TuiColorMode::Mono);
        let entry = ChatEntry {
            dialog: DialogSummary {
                peer: PeerRefData {
                    kind: PeerIdKind::Channel,
                    id: 1,
                    access_hash: None,
                },
                title: "News".to_string(),
                username: None,
                is_forum: false,
                is_broadcast: true,
                is_megagroup: false,
                noforwards: false,
            },
            topics: Vec::new(),
            messages: Vec::new(),
            scanned: 0,
            next_before: None,
            loaded: false,
            loading_before: None,
            error: None,
        };

        let (_, chats_focused) =
            media_empty_state(Some(&entry), false, 0, 40, &theme).expect("unloaded empty state");
        let chats_text: String = chats_focused
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(chats_text.contains("Enter"), "got {chats_text:?}");

        let (_, media_focused) =
            media_empty_state(Some(&entry), true, 0, 40, &theme).expect("unloaded empty state");
        let media_text: String = media_focused
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(media_text.contains('R'), "got {media_text:?}");
        assert!(!media_text.contains("Enter"), "got {media_text:?}");
    }
}
