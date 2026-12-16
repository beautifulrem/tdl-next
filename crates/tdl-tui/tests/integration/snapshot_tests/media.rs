use super::*;

#[test]
fn chats_page_keys_move_one_visible_pane_and_keep_mouse_rows_aligned() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
    app.set_view(TuiView::Chats);
    let template = app.chats.dialogs[0].messages[0].clone();
    app.chats.dialogs[0].messages = (1..=100)
        .rev()
        .map(|id| MessageSummary {
            id,
            ..template.clone()
        })
        .collect();
    for i in 1..40 {
        let mut chat = app.chats.dialogs[1].clone();
        chat.dialog.peer.id += i;
        app.chats.dialogs.push(chat);
    }
    let mut terminal = Terminal::new(TestBackend::new(100, 18)).expect("terminal");
    let mut draw = |app: &mut TuiApp| {
        terminal.draw(|f| render(f, app)).expect("draw");
    };
    draw(&mut app);
    let left = usize::from(app.hitboxes.primary_list_area.expect("chats").height);
    app.handle_key(key(KeyCode::PageDown));
    draw(&mut app);
    assert_eq!(
        (app.chats.selected, app.hitboxes.primary_list_offset),
        (left, left)
    );
    app.handle_key(key(KeyCode::PageUp));
    app.handle_key(key(KeyCode::Right));
    draw(&mut app);
    let rows = app.hitboxes.secondary_list_area.expect("media");
    let height = usize::from(rows.height);
    assert!(height > 2 && height < left);
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::PageDown));
    draw(&mut app);
    assert_eq!(
        (app.chats.media_selected, app.hitboxes.secondary_list_offset),
        (height + 1, height)
    );
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rows.x,
        row: rows.y,
        modifiers: KeyModifiers::NONE,
    });
    assert!(matches!(app.handle_key(key(KeyCode::Char('d'))),
        Some(UiCommand::StartMediaDownload {message, ..}) if message.id == 100 - i32::from(rows.height)));
    app.handle_key(key(KeyCode::PageUp));
    draw(&mut app);
    assert_eq!(
        (app.chats.media_selected, app.hitboxes.secondary_list_offset),
        (0, 0)
    );
    assert_eq!(app.chats.selected, 0);
}

#[test]
fn failed_media_refresh_keeps_the_selected_file_and_cursor() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
    app.set_view(TuiView::Chats);
    app.handle_key(key(KeyCode::Right));
    let chat = &mut app.chats.dialogs[0];
    let peer = chat.dialog.peer.clone();
    chat.messages.push(MessageSummary {
        id: 6,
        ..chat.messages[0].clone()
    });
    chat.next_before = Some(6);
    app.chats.media_selected = 1;
    assert!(matches!(
        app.handle_key(key(KeyCode::Char('R'))),
        Some(UiCommand::LoadChatMedia { before: 0, .. })
    ));
    app.apply_worker_update(WorkerUpdate::ChatMediaLoaded {
        namespace: Namespace::default(),
        peer,
        topics: Vec::new(),
        messages: Vec::new(),
        error: Some("offline".into()),
        before: 0,
    });
    assert_eq!(app.chats.dialogs[0].next_before, Some(6));
    assert!(
        app.status
            .as_ref()
            .is_some_and(|status| status.is_error && status.message.contains("offline"))
    );
    assert!(
        matches!(app.handle_key(key(KeyCode::Char('d'))), Some(UiCommand::StartMediaDownload {message,..}) if message.id==6)
    );
    assert!(matches!(
        app.handle_key(key(KeyCode::Down)),
        Some(UiCommand::LoadChatMedia { before: 6, .. })
    ));
}

#[test]
fn media_index_follows_the_current_query_refresh_and_account() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
    app.set_view(TuiView::Chats);
    app.handle_key(key(KeyCode::Right));
    app.chats.dialogs[0].next_before = Some(10);
    let peer = app.chats.dialogs[0].dialog.peer.clone();
    let original = app.chats.dialogs[0].messages[0].clone();
    let mut older = original.clone();
    older.id = 6;
    older.media.as_mut().expect("media").file_name = Some("match.mp4".into());
    let update = |before, messages| WorkerUpdate::ChatMediaLoaded {
        namespace: Namespace::default(),
        peer: peer.clone(),
        topics: Vec::new(),
        messages,
        error: None,
        before,
    };
    app.handle_key(key(KeyCode::Char('/')));
    assert!(app.handle_paste("bin"));
    assert!(matches!(
        app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::LoadChatMedia { before: 10, .. })
    ));
    app.handle_key(key(KeyCode::Esc));
    app.handle_key(key(KeyCode::Char('/')));
    assert!(app.handle_paste("MP4"));
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    app.apply_worker_update(update(10, vec![older]));
    assert!(matches!(app.handle_key(key(KeyCode::Char('d'))),
        Some(UiCommand::StartMediaDownload {message,..}) if message.id == 6));

    // A fresh page of the same length must discard the old matching offsets.
    app.handle_key(key(KeyCode::Char('R')));
    let replacement = MessageSummary {
        id: 5,
        ..original.clone()
    };
    app.apply_worker_update(update(0, vec![original.clone(), replacement]));
    assert!(app.handle_key(key(KeyCode::Char('d'))).is_none());
    app.handle_key(key(KeyCode::Esc));
    assert!(matches!(app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::StartMediaDownload {message,..}) if message.id == 10));
    app.handle_key(key(KeyCode::End));
    assert!(matches!(
        app.handle_key(key(KeyCode::Down)),
        Some(UiCommand::LoadChatMedia { before: 5, .. })
    ));
    let _ = app.switch_namespace(Namespace::new("work").expect("work"));
    app.apply_worker_update(update(5, vec![original]));
    assert!(app.chats.dialogs.is_empty());
    assert!(app.handle_key(key(KeyCode::Char('d'))).is_none());
}

#[test]
fn scrolling_media_keeps_cached_rows_and_retries_the_same_cursor() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
    app.set_view(TuiView::Chats);
    app.handle_key(key(KeyCode::Right));
    let peer = app.chats.dialogs[0].dialog.peer.clone();
    let mut older = app.chats.dialogs[0].messages[0].clone();
    let mut text = older.clone();
    text.media = None;
    text.id = 7;
    older.id = 8;
    let update = |before, messages, error| WorkerUpdate::ChatMediaLoaded {
        namespace: Namespace::default(),
        peer: peer.clone(),
        topics: Vec::new(),
        messages,
        error,
        before,
    };
    app.chats.dialogs[0].next_before = Some(10);
    draw(&mut app, (120, 20));
    let rows = app.hitboxes.secondary_list_area.expect("media area");
    let cmd = app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: rows.x,
        row: rows.y,
        modifiers: KeyModifiers::NONE,
    });
    assert!(matches!(
        cmd,
        Some(UiCommand::LoadChatMedia { before: 10, .. })
    ));
    assert!(app.handle_key(key(KeyCode::Down)).is_none());
    let frame = screen(&mut app, (120, 20)).join("\n");
    assert!(
        frame.contains("Loading older") && frame.contains("#10"),
        "{frame}"
    );
    assert!(matches!(app.handle_key(key(KeyCode::Char('d'))),
        Some(UiCommand::StartMediaDownload {message,..}) if message.id == 10));
    app.apply_worker_update(update(10, vec![], Some("offline".into())));
    assert_eq!(app.chats.dialogs[0].next_before, Some(10));
    assert!(matches!(app.handle_key(key(KeyCode::Char('d'))),
        Some(UiCommand::StartMediaDownload {message,..}) if message.id == 10));
    assert!(matches!(
        app.handle_key(key(KeyCode::Down)),
        Some(UiCommand::LoadChatMedia { before: 10, .. })
    ));
    let duplicate = app.chats.dialogs[0].messages[0].clone();
    app.apply_worker_update(update(
        10,
        vec![duplicate, text, older.clone(), older.clone()],
        None,
    ));
    assert_eq!(app.chats.dialogs[0].next_before, Some(7));
    assert_eq!(app.chats.dialogs[0].messages.len(), 2);
    assert_eq!(app.chats.dialogs[0].topics.len(), 1);
    assert_eq!(app.chats.media_selected, 1);
    assert!(matches!(
        app.handle_key(key(KeyCode::Down)),
        Some(UiCommand::LoadChatMedia { before: 7, .. })
    ));
    app.apply_worker_update(update(10, vec![], None));
    assert_eq!(app.chats.dialogs[0].loading_before, Some(7));
    app.apply_worker_update(update(7, vec![older], None));
    assert!(app.chats.dialogs[0].next_before.is_none());
    assert!(app.handle_key(key(KeyCode::Down)).is_none());
}

#[test]
fn media_filter_keeps_the_selected_chat_and_downloads_the_visible_row() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
    app.set_view(TuiView::Chats);
    for (id, name) in [(20, "video.mp4"), (30, "clip.MP4")] {
        let mut msg = app.chats.dialogs[0].messages[0].clone();
        msg.id = id;
        msg.media.as_mut().expect("attachment").file_name = Some(name.into());
        app.chats.dialogs[0].messages.push(msg);
    }
    app.handle_key(key(KeyCode::Char('/')));
    assert!(app.handle_paste("testchannel"));
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Char('/')));
    for ch in "mp4".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    app.handle_key(key(KeyCode::Enter));
    let text = screen(&mut app, (120, 30)).join("\n");
    assert!(
        text.contains("Test Channel") && text.contains("video.mp4") && text.contains("clip.MP4"),
        "{text}"
    );
    assert!(!text.contains("テスト.bin"));
    app.handle_key(key(KeyCode::End));
    assert_eq!(app.chats.media_selected, 1);
    assert!(matches!(app.handle_key(key(KeyCode::Char('d'))),
        Some(UiCommand::StartMediaDownload { message, .. }) if message.id == 30));
    let list = app.hitboxes.secondary_list_area.expect("visible files");
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: list.x,
        row: list.y,
        modifiers: KeyModifiers::NONE,
    });
    assert!(matches!(app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::StartMediaDownload { message, .. }) if message.id == 20));
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.filter_query, "testchannel");
    app.handle_key(key(KeyCode::Char('/')));
    assert!(app.handle_paste("#30"));
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::StartMediaDownload { message, .. }) if message.id == 30));
    app.handle_key(key(KeyCode::Esc));
    app.handle_key(key(KeyCode::Char('/')));
    assert!(app.handle_paste("no match"));
    app.handle_key(key(KeyCode::Enter));
    let text = screen(&mut app, (120, 30)).join("\n");
    assert!(text.contains("No matching files.") && text.contains("Test Channel"));
    assert!(app.handle_key(key(KeyCode::Char('d'))).is_none());
    app.set_view(TuiView::Queue);
    app.set_view(TuiView::Chats);
    app.handle_key(key(KeyCode::Right));
    assert!(matches!(app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::StartMediaDownload { message, .. }) if message.id == 10));
}

#[test]
fn unnamed_attachments_use_readable_document_and_photo_names() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
    app.set_view(TuiView::Chats);
    let msg = &app.chats.dialogs[0].messages[0];
    let doc = msg.media.as_ref().expect("attachment").location.clone();
    let photo = FileLocation::Photo {
        dc_id: 1,
        id: 86,
        access_hash: 1,
        file_reference: vec![],
        thumb_size: "x".into(),
    };
    let avatar = FileLocation::PeerPhoto {
        dc_id: 1,
        peer: msg.peer.clone(),
        photo_id: 27,
        big: true,
    };
    for (location, mime, expected) in [
        (doc.clone(), Some("audio/ogg"), "500.ogg"),
        (doc, Some("application/octet-stream"), "500.bin"),
        (photo, None, "photo_86.jpg"),
        (avatar, None, "peer_photo_27.jpg"),
    ] {
        let media = app.chats.dialogs[0].messages[0]
            .media
            .as_mut()
            .expect("media");
        media.location = location;
        media.file_name = Some("   ".into());
        media.mime_type = mime.map(str::to_owned);
        let text = screen(&mut app, (120, 30)).join("\n");
        assert!(text.contains(expected), "{expected} missing from {text}");
    }
}

#[test]
fn chats_media_ids_use_dynamic_width_for_large_ids() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    app.chats.dialogs[0].messages[0].id = 1_234_567;
    app.set_view(TuiView::Chats);
    app.chats.focus = tdl_tui::ChatsPaneFocus::MediaList;
    let text = screen(&mut app, (120, 30)).join("\n");
    assert!(
        text.contains("#1234567"),
        "large id was truncated or padded incorrectly: {text}"
    );
}
