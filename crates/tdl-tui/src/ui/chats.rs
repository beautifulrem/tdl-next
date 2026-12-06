use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use tdl_core::format_binary_bytes;

use crate::state::{ChatEntry, ChatsPaneFocus, TuiApp, message_media_name};
use crate::text::{sanitize_single_line, truncate_to_width};
use crate::ui::kit::{self, Align, ListRender};

pub(super) fn render(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect) {
    let (chats_area, media_area) = if area.width < 30 {
        match app.chats_focus {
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
    if let Some(a) = chats_area {
        let (rows, offset) = draw_chats(frame, app, a);
        app.hitboxes.primary_list_area = rows;
        app.hitboxes.primary_list_offset = offset;
    }
    if let Some(b) = media_area {
        let (rows, offset) = draw_media(frame, app, b);
        app.hitboxes.secondary_list_area = rows;
        app.hitboxes.secondary_list_offset = offset;
    }
    if let (Some(a), Some(_)) = (chats_area, media_area)
        && app.chats_focus == ChatsPaneFocus::ChatsList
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

fn draw_chats(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) -> (Option<Rect>, usize) {
    let theme = &app.theme;
    let dialogs = app.filtered_dialogs();
    let focused = app.chats_focus == ChatsPaneFocus::ChatsList;
    let title = if app.dialogs_error.is_some() && !dialogs.is_empty() {
        "Chats [!]"
    } else {
        "Chats"
    };
    let block = kit::panel(theme, title, Some(dialogs.len()), focused, area.width);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return (None, 0);
    }
    let w = usize::from(inner.width);

    if dialogs.is_empty() {
        let (headline, hint) = if app.dialogs_loading {
            (
                format!("{} Loading chats…", tdl_core::brand::spinner(app.ticks)),
                Line::default(),
            )
        } else if let Some(err) = &app.dialogs_error {
            (
                "Can't reach Telegram.".to_string(),
                Line::styled(truncate_to_width(&sanitize_single_line(err), w), theme.err)
                    .centered(),
            )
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
    let (rows, start) = ListRender {
        header: None,
        total: dialogs.len(),
        selected: app.chats_selected,
        highlight: Some(if focused { theme.selection } else { theme.key }),
        theme,
        row: |idx: usize| {
            let entry = dialogs[idx];
            let title = sanitize_single_line(&entry.dialog.title);
            let handle = entry
                .dialog
                .username
                .as_deref()
                .map(|u| format!(" @{}", sanitize_single_line(u)))
                .unwrap_or_default();
            let title_w = crate::text::display_width(&title).min(name_w);
            let mut spans = kit::row(vec![(title, title_w, Align::Left, theme.base)]).spans;
            let rest = name_w - title_w;
            let fitted_handle = truncate_to_width(&handle, rest);
            let pad = " ".repeat(rest.saturating_sub(crate::text::display_width(&fitted_handle)));
            spans.push(Span::styled(format!("{fitted_handle}{pad}"), theme.muted));
            if kind_w > 0 {
                spans.push(Span::raw("  "));
                spans.extend(
                    kit::row(vec![(
                        chat_kind(entry).to_string(),
                        kind_w,
                        Align::Right,
                        theme.muted,
                    )])
                    .spans,
                );
            }
            Line::from(spans)
        },
    }
    .render(frame, inner);
    (Some(rows), start)
}

fn media_empty_state(
    entry: Option<&ChatEntry>,
    ticks: u64,
    w: usize,
    theme: &crate::theme::TuiTheme,
) -> Option<(String, Line<'static>)> {
    let Some(entry) = entry else {
        let hint = kit::key_hints(theme, &[("Enter", "open the selected chat")], w).centered();
        return Some(("Pick a chat to see its files.".to_string(), hint));
    };
    if entry.loading {
        let headline = format!("{} Loading messages…", tdl_core::brand::spinner(ticks));
        return Some((headline, Line::default()));
    }
    if let Some(err) = &entry.error {
        let hint =
            Line::styled(truncate_to_width(&sanitize_single_line(err), w), theme.err).centered();
        return Some(("Couldn't load this chat.".to_string(), hint));
    }
    if !entry.loaded {
        let hint = kit::key_hints(theme, &[("Enter", "load messages")], w).centered();
        return Some(("Not loaded yet.".to_string(), hint));
    }
    None
}

fn draw_media(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) -> (Option<Rect>, usize) {
    let theme = &app.theme;
    let focused = app.chats_focus == ChatsPaneFocus::MediaList;
    let dialogs = app.filtered_dialogs();
    let entry = dialogs.get(app.chats_selected).copied();
    let title = entry.map_or_else(
        || "Media".to_string(),
        |e| format!("Media · {}", sanitize_single_line(&e.dialog.title)),
    );
    let media = entry.map(ChatEntry::media_messages).unwrap_or_default();
    let count = entry.filter(|e| e.loaded).map(|_| media.len());
    let block = kit::panel(theme, &title, count, focused, area.width);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return (None, 0);
    }
    let w = usize::from(inner.width);

    if let Some((headline, hint)) = media_empty_state(entry, app.ticks, w, theme) {
        kit::empty_state(frame, inner, &app.fx, theme, &headline, hint);
        return (None, 0);
    }
    let Some(entry) = entry else {
        return (None, 0);
    };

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

    if media.is_empty() {
        let headline = format!("No files in the last {} messages.", entry.messages.len());
        let hint = kit::key_hints(theme, &[("R", "reload")], w).centered();
        kit::empty_state(frame, list_area, &app.fx, theme, &headline, hint);
        return (None, 0);
    }

    let id_w = media
        .iter()
        .map(|m| m.id.to_string().len() + 1)
        .max()
        .unwrap_or(2);
    let wide = w >= 40;
    let fixed: &[usize] = if wide { &[id_w, 9] } else { &[id_w] };
    let name_w = kit::flex_width(w, fixed);
    let (rows, start) = ListRender {
        header: None,
        total: media.len(),
        selected: app.media_selected,
        highlight: focused.then_some(theme.selection),
        theme,
        row: |idx: usize| {
            let msg = media[idx];
            let mut cells = vec![
                (format!("#{}", msg.id), id_w, Align::Right, theme.muted),
                (message_media_name(msg), name_w, Align::Left, theme.base),
            ];
            if wide {
                let size = msg
                    .media
                    .as_ref()
                    .and_then(|m| m.size)
                    .map_or_else(|| "?".to_string(), format_binary_bytes);
                cells.push((size, 9, Align::Right, theme.muted));
            }
            kit::row(cells)
        },
    }
    .render(frame, list_area);
    (Some(rows), start)
}
