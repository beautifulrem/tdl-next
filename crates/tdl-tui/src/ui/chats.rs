use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, Paragraph};
use tdl_core::format_binary_bytes;

use crate::state::{ChatsPaneFocus, TuiApp, message_media_name};
use crate::text::{pad_to_width, sanitize_single_line, truncate_to_width};
use crate::ui::{make_block, visible_window};

pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect, compact_title: bool) {
    if area.width < 30 {
        match app.chats_focus {
            ChatsPaneFocus::ChatsList => render_chats_pane(frame, app, area, compact_title),
            ChatsPaneFocus::MediaList => render_media_pane(frame, app, area, compact_title),
        }
        return;
    }

    let chunks = if area.width >= 72 {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
            .split(area)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
            .split(area)
    };

    render_chats_pane(frame, app, chunks[0], compact_title);
    render_media_pane(frame, app, chunks[1], compact_title);
}

fn render_chats_pane(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect, compact_title: bool) {
    let dialogs = app.filtered_dialogs();
    let focused = app.chats_focus == ChatsPaneFocus::ChatsList;
    let err_suffix = if app.dialogs_error.is_some() && !dialogs.is_empty() {
        " [!]"
    } else {
        ""
    };
    let title = if compact_title {
        format!("Chats ({}){err_suffix}", dialogs.len())
    } else {
        format!("Chats ({}){err_suffix} [Enter:Load]", dialogs.len())
    };

    let inner_w = usize::from(area.width.saturating_sub(2));
    let inner_h = usize::from(area.height.saturating_sub(2));
    let block = make_block(app, &title, inner_w, focused);

    if area.height < 3 || area.width < 4 {
        frame.render_widget(block, area);
        return;
    }

    let inner_rect = block.inner(area);

    if app.dialogs_loading && dialogs.is_empty() {
        let msg = truncate_to_width("Loading dialogs…", inner_w);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, app.theme.muted))).block(block),
            area,
        );
        app.hitboxes.primary_list_area = Some(inner_rect);
        return;
    }

    if let Some(ref err) = app.dialogs_error
        && dialogs.is_empty()
    {
        let msg = truncate_to_width(&format!("Offline / unauthenticated: {err}"), inner_w);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, app.theme.warn))).block(block),
            area,
        );
        app.hitboxes.primary_list_area = Some(inner_rect);
        return;
    }

    if dialogs.is_empty() {
        let msg = truncate_to_width("No dialogs found (press R to refresh).", inner_w);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, app.theme.muted))).block(block),
            area,
        );
        app.hitboxes.primary_list_area = Some(inner_rect);
        return;
    }

    let (start, end) = visible_window(app.chats_selected, dialogs.len(), inner_h);

    let rows: Vec<ListItem<'static>> = dialogs[start..end]
        .iter()
        .enumerate()
        .map(|(rel_idx, entry)| {
            let idx = start + rel_idx;
            let selected = idx == app.chats_selected;
            let uname = entry
                .dialog
                .username
                .as_deref()
                .map(|u| format!(" @{u}"))
                .unwrap_or_default();
            let tag = if entry.dialog.is_forum {
                " [forum]"
            } else if entry.dialog.is_broadcast {
                " [ch]"
            } else {
                ""
            };
            let raw = format!(
                "{}{}{}",
                sanitize_single_line(&entry.dialog.title),
                uname,
                tag
            );
            let fitted = pad_to_width(&raw, inner_w);
            let style = if selected {
                app.theme.selection
            } else {
                app.theme.base
            };
            ListItem::new(Line::from(Span::styled(fitted, style)))
        })
        .collect();

    frame.render_widget(List::new(rows).block(block), area);
    app.hitboxes.primary_list_area = Some(inner_rect);
    app.hitboxes.primary_list_offset = start;
}

fn render_media_pane(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect, compact_title: bool) {
    let focused = app.chats_focus == ChatsPaneFocus::MediaList;
    let dialogs = app.filtered_dialogs();
    let selected_entry = dialogs.get(app.chats_selected).copied();

    let title = match (compact_title, selected_entry) {
        (true, _) => "Chats Media".to_string(),
        (false, Some(entry)) => format!(
            "Media: {} [l:Focus d:Download]",
            sanitize_single_line(&entry.dialog.title)
        ),
        (false, None) => "Media [Enter on chat to load]".to_string(),
    };

    let inner_w = usize::from(area.width.saturating_sub(2));
    let inner_h = usize::from(area.height.saturating_sub(2));
    let block = make_block(app, &title, inner_w, focused);

    if area.height < 3 || area.width < 4 {
        frame.render_widget(block, area);
        return;
    }

    let inner_rect = block.inner(area);

    let Some(entry) = selected_entry else {
        let msg = truncate_to_width("Select a chat and press Enter to load media.", inner_w);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, app.theme.muted))).block(block),
            area,
        );
        return;
    };

    if entry.loading {
        let msg = truncate_to_width("Loading topics and media messages…", inner_w);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, app.theme.muted))).block(block),
            area,
        );
        return;
    }

    if let Some(ref err) = entry.error {
        let msg = truncate_to_width(&format!("Error loading chat: {err}"), inner_w);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, app.theme.err))).block(block),
            area,
        );
        return;
    }

    if !entry.loaded {
        let msg = truncate_to_width("Press Enter to lazy-load messages & media.", inner_w);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, app.theme.muted))).block(block),
            area,
        );
        return;
    }

    let media_msgs = entry.media_messages();
    if media_msgs.is_empty() {
        let mut lines = Vec::new();
        if !entry.topics.is_empty() {
            let topics_str = entry
                .topics
                .iter()
                .map(|t| sanitize_single_line(&t.title))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(Line::from(Span::styled(
                truncate_to_width(&format!("Topics: {topics_str}"), inner_w),
                app.theme.header,
            )));
        }
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                &format!(
                    "No media items ({} messages fetched).",
                    entry.messages.len()
                ),
                inner_w,
            ),
            app.theme.muted,
        )));
        for msg in entry
            .messages
            .iter()
            .take(inner_h.saturating_sub(lines.len()))
        {
            let preview = format!("#{} {}", msg.id, sanitize_single_line(&msg.text));
            lines.push(Line::from(Span::styled(
                truncate_to_width(&preview, inner_w),
                app.theme.base,
            )));
        }
        frame.render_widget(Paragraph::new(lines).block(block), area);
        return;
    }

    let topic_header_rows = usize::from(!entry.topics.is_empty() && inner_h >= 4);
    let list_rows_budget = inner_h.saturating_sub(topic_header_rows);

    let list_hitbox = Rect {
        x: inner_rect.x,
        y: inner_rect
            .y
            .saturating_add(u16::try_from(topic_header_rows).unwrap_or(0)),
        width: inner_rect.width,
        height: inner_rect
            .height
            .saturating_sub(u16::try_from(topic_header_rows).unwrap_or(0)),
    };

    let (start, end) = visible_window(app.media_selected, media_msgs.len(), list_rows_budget);

    let mut items: Vec<ListItem<'static>> = Vec::with_capacity(topic_header_rows + (end - start));
    if topic_header_rows == 1 {
        let topics_str = entry
            .topics
            .iter()
            .map(|t| sanitize_single_line(&t.title))
            .collect::<Vec<_>>()
            .join(", ");
        items.push(ListItem::new(Line::from(Span::styled(
            truncate_to_width(&format!("Topics: {topics_str}"), inner_w),
            app.theme.header,
        ))));
    }

    let id_width = media_msgs[start..end]
        .iter()
        .map(|msg| msg.id.to_string().len())
        .max()
        .unwrap_or(5)
        .max(5);

    for (rel_idx, msg) in media_msgs[start..end].iter().enumerate() {
        let idx = start + rel_idx;
        let selected = focused && idx == app.media_selected;
        let name = message_media_name(msg);
        let size = msg
            .media
            .as_ref()
            .and_then(|m| m.size)
            .map_or_else(|| "?".to_string(), format_binary_bytes);

        let line = if inner_w >= 44 {
            let name_w = inner_w.saturating_sub(id_width + 14).max(10);
            format!(
                "#{} {} {}",
                pad_to_width(&msg.id.to_string(), id_width),
                pad_to_width(&name, name_w),
                pad_to_width(&size, 10),
            )
        } else {
            truncate_to_width(&format!("#{} {name}", msg.id), inner_w)
        };
        let fitted = pad_to_width(&line, inner_w);
        let style = if selected {
            app.theme.selection
        } else {
            app.theme.base
        };
        items.push(ListItem::new(Line::from(Span::styled(fitted, style))));
    }

    frame.render_widget(List::new(items).block(block), area);
    app.hitboxes.secondary_list_area = Some(list_hitbox);
    app.hitboxes.secondary_list_offset = start;
}
