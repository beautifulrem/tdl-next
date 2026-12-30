use super::*;

#[test]
fn keybindings_mouse_help_filter_chats_and_accounts_interactions() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));

    // Render initial header so mouse tab hitboxes are populated.
    draw(&mut app, (100, 28));

    // Tab / BackTab cycle all 6 views.
    assert_eq!(app.active_view, TuiView::Transfers);
    for expected in [
        TuiView::Queue,
        TuiView::History,
        TuiView::Chats,
        TuiView::Network,
        TuiView::Accounts,
        TuiView::Transfers,
    ] {
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.active_view, expected);
    }
    app.handle_key(key(KeyCode::BackTab));
    assert_eq!(app.active_view, TuiView::Accounts);
    app.handle_key(key(KeyCode::Char('1')));
    assert_eq!(app.active_view, TuiView::Transfers);

    // Help overlay opens with '?' and closes with Esc without quitting.
    assert!(app.handle_key(key(KeyCode::Char('?'))).is_none());
    assert!(app.show_help);
    let help_text = screen(&mut app, (100, 28)).join("\n");
    assert!(help_text.contains("Help"));
    assert!(help_text.contains("Keyboard"));
    assert!(help_text.contains("Quit"));
    // On a short terminal the overlay clips, but the exit keys must stay visible.
    let short_text = screen(&mut app, (60, 10)).join("\n");
    assert!(short_text.contains("close Help") && short_text.contains("Quit"));
    draw(&mut app, (100, 28));
    assert!(app.handle_key(key(KeyCode::Esc)).is_none());
    assert!(!app.show_help);

    // Filter mode with '/' and Esc clear.
    app.handle_key(key(KeyCode::Char('/')));
    assert!(app.filter_active);
    app.handle_key(key(KeyCode::Char('c')));
    app.handle_key(key(KeyCode::Enter));
    assert!(!app.filter_active);
    assert_eq!(app.filter_query, "c");
    app.handle_key(key(KeyCode::Esc));
    assert!(app.filter_query.is_empty());

    // Mouse click on Chats tab hitbox switches to Chats.
    let chats_rect = app.hitboxes.header_tabs[TuiView::Chats.index()]
        .expect("chats hitbox")
        .0;
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: chats_rect.x + 1,
        row: chats_rect.y,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(app.active_view, TuiView::Chats);

    // Chats: Enter loads selected chat while keeping j/k navigating ChatsList; l focuses MediaList; d downloads.
    let cmd = app.handle_key(key(KeyCode::Enter));
    assert!(matches!(cmd, Some(UiCommand::LoadChatMedia { .. })));
    app.handle_key(key(KeyCode::Char('j')));
    assert_eq!(app.chats.selected, 1);
    app.handle_key(key(KeyCode::Char('k')));
    assert_eq!(app.chats.selected, 0);
    app.handle_key(key(KeyCode::Char('l')));
    assert!(app.chats.dialogs[0].loading_before.is_some());
    assert!(app.handle_key(key(KeyCode::Char('d'))).is_none());
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    let mut fresh = app.chats.dialogs[0].messages.clone();
    fresh[0].id = 456;
    app.apply_worker_update(WorkerUpdate::ChatMediaLoaded {
        before: 0,
        namespace: app.active_namespace.clone(),
        peer: app.chats.dialogs[0].dialog.peer.clone(),
        messages: fresh,
        topics: Vec::new(),
        error: None,
    });
    let dl_cmd = app.handle_key(key(KeyCode::Char('d')));
    assert!(
        matches!(dl_cmd, Some(UiCommand::StartMediaDownload { message, .. }) if message.id == 456)
    );
    app.chats.media_selected = 99;
    assert!(app.handle_key(key(KeyCode::Char('d'))).is_none());
    app.chats.media_selected = 0;
    assert!(matches!(
        app.handle_key(key(KeyCode::Char('R'))),
        Some(UiCommand::LoadChatMedia { .. })
    ));
    assert!(app.handle_key(key(KeyCode::Char('d'))).is_none());
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());

    // Accounts: j + Enter switches active namespace.
    app.handle_key(key(KeyCode::Char('6')));
    assert_eq!(app.active_view, TuiView::Accounts);
    app.handle_key(key(KeyCode::Char('j')));
    let sw_cmd = app.handle_key(key(KeyCode::Enter));
    assert!(matches!(
        sw_cmd,
        Some(UiCommand::SwitchNamespace(ref ns)) if ns.as_str() == "work"
    ));
    assert_eq!(app.active_namespace.as_str(), "work");

    // q returns Quit.
    assert!(matches!(
        app.handle_key(key(KeyCode::Char('q'))),
        Some(UiCommand::Quit)
    ));
    assert_eq!(display_width("中文"), 4);
}

#[test]
fn auth_modals_mask_secrets_and_mouse_scroll_row_click_work() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));

    // Queue view: p/r/x emit PauseTask / ResumeTask / CancelTask.
    app.handle_key(key(KeyCode::Char('2')));
    assert_eq!(app.active_view, TuiView::Queue);
    draw(&mut app, (100, 30));
    assert!(matches!(
        app.handle_key(key(KeyCode::Char('p'))),
        Some(UiCommand::PauseTask(_))
    ));
    assert!(matches!(
        app.handle_key(key(KeyCode::Char('r'))),
        Some(UiCommand::ResumeTask(_))
    ));
    assert!(matches!(
        app.handle_key(key(KeyCode::Char('x'))),
        Some(UiCommand::CancelTask(_))
    ));

    // Accounts view: c opens Phone modal, Q opens QR modal, i opens tdata modal (passcode masked), L logs out.
    app.handle_key(key(KeyCode::Char('6')));
    assert_eq!(app.active_view, TuiView::Accounts);
    draw(&mut app, (100, 30));

    // Click row 1 ("work") via primary_list_area hitbox + scroll wheel.
    let list_rect = app.hitboxes.primary_list_area.expect("accounts hitbox");
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: list_rect.x + 1,
        row: list_rect.y + 1,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(app.accounts.selected, 1);
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: list_rect.x + 1,
        row: list_rect.y + 1,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(app.accounts.selected, 0);

    // Phone login modal (the intentionally signed-in active namespace refuses c/Q,
    // so exercise login entry points as an unauthenticated account).
    clear_active_profile(&mut app);
    app.handle_key(key(KeyCode::Char('c')));
    for ch in "+15550100".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    let start_cmd = app.handle_key(key(KeyCode::Enter));
    assert!(matches!(
        start_cmd,
        Some(UiCommand::LoginCodeStart { ref phone, .. }) if phone == "+15550100"
    ));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.auth.modal.is_none());

    // tdata modal masks passcode with '*'
    app.handle_key(key(KeyCode::Char('i')));
    app.handle_key(key(KeyCode::Tab)); // switch to passcode field
    for ch in "s3cr3t!".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    let modal_text = screen(&mut app, (100, 30)).join("\n");
    assert!(!modal_text.contains("s3cr3t!"), "passcode must be masked");
    assert!(modal_text.contains("•••••••"));
    app.handle_key(key(KeyCode::Esc));

    // QR login & Logout
    assert!(matches!(
        app.handle_key(key(KeyCode::Char('Q'))),
        Some(UiCommand::LoginQrStart { .. })
    ));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.handle_key(key(KeyCode::Char('L'))).is_none());
    assert!(matches!(
        app.auth.modal,
        Some(tdl_tui::AuthModal::ConfirmLogout { .. })
    ));
    assert!(matches!(
        app.handle_key(key(KeyCode::Char('y'))),
        Some(UiCommand::Logout(Some(_)))
    ));

    // Theme cycle 't'
    let before = app.theme.color_mode;
    app.handle_key(key(KeyCode::Char('t')));
    assert_ne!(app.theme.color_mode, before);
}

#[test]
fn chats_enter_ignores_duplicate_when_loading_and_tasks_loaded_syncs_snapshots() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    app.set_view(TuiView::Chats);

    // First Enter triggers LoadChatMedia and requests the first page.
    let first = app.handle_key(key(KeyCode::Enter));
    assert!(matches!(first, Some(UiCommand::LoadChatMedia { .. })));
    assert!(app.chats.dialogs[0].loading_before.is_some());

    // Second Enter while still loading must not emit duplicate LoadChatMedia.
    let second = app.handle_key(key(KeyCode::Enter));
    assert!(second.is_none());

    // TasksLoaded must sync live_snapshots state when a task becomes non-active (e.g. Completed).
    let active_id = app
        .filtered_active_transfers()
        .first()
        .expect("active task")
        .task_id;
    let mut completed = app
        .transfers
        .persisted_tasks
        .get(&active_id)
        .expect("persisted")
        .clone();
    completed.state = TransferState::Completed;
    completed.updated_at_ms += 100;
    app.apply_worker_update(WorkerUpdate::TasksLoaded {
        namespace: app.active_namespace.clone(),
        tasks: vec![completed],
    });
    assert!(
        app.filtered_active_transfers()
            .iter()
            .all(|s| s.task_id != active_id),
        "completed task should no longer appear in active transfers"
    );
}

#[test]
fn enter_toggles_transfer_and_queue_details() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    // Transfers & Queue: Enter toggles detail pane visibly off and back on.
    assert!(screen(&mut app, (100, 28)).join("\n").contains("Details"));
    app.handle_key(key(KeyCode::Enter));
    assert!(
        !screen(&mut app, (100, 28)).join("\n").contains("Details"),
        "Enter must collapse Transfers detail pane"
    );
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Char('2')));
    assert!(screen(&mut app, (100, 28)).join("\n").contains("Details"));
    app.handle_key(key(KeyCode::Enter));
    assert!(!screen(&mut app, (100, 28)).join("\n").contains("Details"));
}

#[test]
fn refresh_retries_after_a_dialog_error() {
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Color),
    );
    app.handle_key(key(KeyCode::Char('4')));
    assert_eq!(app.active_view, TuiView::Chats);

    // 1. Initial load failure on empty dialogs: shows inline `R reload` hint and footer error.
    app.apply_worker_update(WorkerUpdate::DialogsLoaded {
        namespace: app.active_namespace.clone(),
        dialogs: Vec::new(),
        error: Some("temporary offline".to_string()),
    });
    assert!(app.status.as_ref().is_some_and(|s| {
        s.is_error
            && s.message
                .contains("Refresh dialogs failed: temporary offline")
    }));
    let err_lines = screen(&mut app, (100, 28));
    let err_frame = err_lines.join("\n");
    let err_footer = err_lines.last().expect("footer row");
    assert!(err_frame.contains("Can't reach Telegram."), "{err_frame}");
    assert!(err_frame.contains("temporary offline"), "{err_frame}");
    assert!(err_frame.contains("R reload"), "{err_frame}");
    assert!(
        err_footer.contains("Refresh dialogs failed: temporary offline"),
        "{err_footer}"
    );
    assert!(!err_footer.contains("Enter open"), "{err_footer}");

    // Short panel (inner.height < 3): drops padding and detail so headline and `R reload` stay visible.
    let short_frame = screen(&mut app, (80, 6)).join("\n");
    assert!(
        short_frame.contains("Can't reach Telegram."),
        "{short_frame}"
    );
    assert!(short_frame.contains("R reload"), "{short_frame}");

    // 2. Pressing `R` starts reload and clears the stale dialog error banner while loading.
    let refresh_cmd = app.handle_key(key(KeyCode::Char('R')));
    assert!(matches!(refresh_cmd, Some(UiCommand::LoadDialogs)));
    assert!(app.chats.dialogs_loading);
    assert!(app.chats.dialogs_error.is_none());
    assert!(app.status.is_none());
    let loading_lines = screen(&mut app, (100, 28));
    let loading_frame = loading_lines.join("\n");
    let loading_footer = loading_lines.last().expect("footer row");
    assert!(loading_frame.contains("Loading chats…"), "{loading_frame}");
    assert!(loading_footer.contains("Enter open"), "{loading_footer}");
    assert!(loading_footer.contains("R reload"), "{loading_footer}");

    // 3. Recovery with populated English and Chinese dialogs restores list and footer hints.
    let recovered_dialogs = vec![
        DialogSummary {
            peer: PeerRefData {
                id: 3001,
                kind: PeerIdKind::Channel,
                access_hash: Some(11),
            },
            title: "Engineering Docs".to_string(),
            username: Some("engdocs".to_string()),
            is_forum: false,
            is_broadcast: true,
            is_megagroup: false,
            noforwards: false,
        },
        DialogSummary {
            peer: PeerRefData {
                id: 3002,
                kind: PeerIdKind::Channel,
                access_hash: Some(22),
            },
            title: "项目文档".to_string(),
            username: Some("projdocs".to_string()),
            is_forum: false,
            is_broadcast: true,
            is_megagroup: false,
            noforwards: false,
        },
    ];
    app.apply_worker_update(WorkerUpdate::DialogsLoaded {
        namespace: app.active_namespace.clone(),
        dialogs: recovered_dialogs,
        error: None,
    });
    app.on_tick();
    app.handle_key(key(KeyCode::Esc));
    assert!(app.status.is_none());
    assert!(app.chats.dialogs_error.is_none());
    let ok_lines = screen(&mut app, (100, 28));
    let ok_frame = ok_lines.join("\n");
    let ok_footer = ok_lines.last().expect("footer row");
    assert!(ok_frame.contains("Engineering Docs"), "{ok_frame}");
    assert!(ok_frame.replace(' ', "").contains("项目文档"), "{ok_frame}");
    assert!(!ok_frame.contains("Chats [!]"), "{ok_frame}");
    assert!(ok_footer.contains("Enter open"), "{ok_footer}");
    assert!(ok_footer.contains("R reload"), "{ok_footer}");

    // 4. Reload failure with previously cached dialogs shows `Chats [!]` and error banner,
    //    and direct recovery to an empty dialog list clears both and restores footer hints.
    app.apply_worker_update(WorkerUpdate::DialogsLoaded {
        namespace: app.active_namespace.clone(),
        dialogs: Vec::new(),
        error: Some("network timeout".to_string()),
    });
    let cached_err_lines = screen(&mut app, (100, 28));
    let cached_err_frame = cached_err_lines.join("\n");
    let cached_err_footer = cached_err_lines.last().expect("footer row");
    assert!(cached_err_frame.contains("Chats [!]"), "{cached_err_frame}");
    assert!(
        cached_err_footer.contains("Refresh dialogs failed: network timeout"),
        "{cached_err_footer}"
    );

    app.apply_worker_update(WorkerUpdate::DialogsLoaded {
        namespace: app.active_namespace.clone(),
        dialogs: Vec::new(),
        error: None,
    });
    app.on_tick();
    app.handle_key(key(KeyCode::Esc));
    assert!(app.status.is_none());
    assert!(app.chats.dialogs_error.is_none());
    let empty_ok_lines = screen(&mut app, (100, 28));
    let empty_ok_frame = empty_ok_lines.join("\n");
    let empty_ok_footer = empty_ok_lines.last().expect("footer row");
    assert!(
        empty_ok_frame.contains("No chats found."),
        "{empty_ok_frame}"
    );
    assert!(empty_ok_frame.contains("R reload"), "{empty_ok_frame}");
    assert!(!empty_ok_frame.contains("Chats [!]"), "{empty_ok_frame}");
    assert!(empty_ok_footer.contains("Enter open"), "{empty_ok_footer}");
    assert!(empty_ok_footer.contains("R reload"), "{empty_ok_footer}");
}

#[test]
fn dialog_reload_preserves_info_toasts_and_unrelated_errors() {
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Color),
    );
    app.handle_key(key(KeyCode::Char('4')));

    // Non-error info toast is preserved across `R` retry and successful `DialogsLoaded`.
    app.handle_key(key(KeyCode::Char('t')));
    let toast_msg = app
        .status
        .as_ref()
        .expect("theme info toast")
        .message
        .clone();
    assert!(!app.status.as_ref().expect("info toast").is_error);

    assert!(matches!(
        app.handle_key(key(KeyCode::Char('R'))),
        Some(UiCommand::LoadDialogs)
    ));
    assert_eq!(
        app.status
            .as_ref()
            .map(|s| (s.is_error, s.message.as_str())),
        Some((false, toast_msg.as_str()))
    );

    app.apply_worker_update(WorkerUpdate::DialogsLoaded {
        namespace: app.active_namespace.clone(),
        dialogs: Vec::new(),
        error: None,
    });
    assert_eq!(
        app.status
            .as_ref()
            .map(|s| (s.is_error, s.message.as_str())),
        Some((false, toast_msg.as_str()))
    );

    // Unrelated error banner is also preserved across `R` retry and successful `DialogsLoaded`.
    app.apply_worker_update(WorkerUpdate::StatusBanner {
        namespace: app.active_namespace.clone(),
        is_error: true,
        message: "Worker disconnected; restart the TUI to retry".to_string(),
    });
    assert!(matches!(
        app.handle_key(key(KeyCode::Char('R'))),
        Some(UiCommand::LoadDialogs)
    ));
    assert_eq!(
        app.status
            .as_ref()
            .map(|s| (s.is_error, s.message.as_str())),
        Some((true, "Worker disconnected; restart the TUI to retry"))
    );

    app.apply_worker_update(WorkerUpdate::DialogsLoaded {
        namespace: app.active_namespace.clone(),
        dialogs: Vec::new(),
        error: None,
    });
    assert_eq!(
        app.status
            .as_ref()
            .map(|s| (s.is_error, s.message.as_str())),
        Some((true, "Worker disconnected; restart the TUI to retry"))
    );
}

#[test]
fn modified_keys_do_not_trigger_plain_shortcuts() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    for (ch, modifiers) in [
        ('x', KeyModifiers::CONTROL),
        ('p', KeyModifiers::CONTROL),
        ('r', KeyModifiers::CONTROL),
        ('q', KeyModifiers::CONTROL),
        ('q', KeyModifiers::ALT),
    ] {
        assert!(
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), modifiers))
                .is_none()
        );
    }
    assert!(matches!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(UiCommand::Quit)
    ));
}

#[test]
fn filter_keeps_footer_errors_visible() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    // Active filter_query does NOT suppress footer StatusBanner errors/messages.
    app.filter_query = "work".to_string();
    app.apply_engine_event(EngineEvent::Error {
        task_id: None,
        message: "auth failed".to_string(),
        retryable: false,
    });
    let footer_frame = screen(&mut app, (100, 28)).join("\n");
    assert!(
        footer_frame.contains("/work   ✗ auth failed"),
        "expected combined filter+error footer, got:\n{footer_frame}"
    );
}

#[test]
fn paused_transfer_drops_speed_and_rejects_stale_running_state() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    // Transfer >100% clamps to 100%, and TaskStateChanged to Paused zeroes speed & prevents stale resurrection.
    let active_id = app.filtered_active_transfers()[0].task_id;
    app.transfers
        .live_snapshots
        .get_mut(&active_id)
        .expect("snap")
        .bytes_done = 15_000;
    let pct_frame = screen(&mut app, (100, 28)).join("\n");
    assert!(pct_frame.contains("100%"));
    assert!(!pct_frame.contains("150%"));

    // An unfinished transfer one byte short never reads 100% (the CLI rounds down too).
    let snap = app
        .transfers
        .live_snapshots
        .get_mut(&active_id)
        .expect("snap");
    snap.bytes_done = snap.total_bytes - 1;
    let almost_frame = screen(&mut app, (100, 28)).join("\n");
    assert!(
        almost_frame.contains("99%") && !almost_frame.contains("100%"),
        "expected 99% for an unfinished transfer, got:\n{almost_frame}"
    );

    app.apply_engine_event(EngineEvent::TaskStateChanged {
        task_id: active_id,
        from: Some(TransferState::Running),
        to: TransferState::Paused,
        reason: None,
        at_ms: 2_000,
    });
    let paused_snap = app.transfers.live_snapshots.get(&active_id).expect("snap");
    assert_eq!(paused_snap.bytes_per_sec, 0);
    assert_eq!(paused_snap.active_workers, 0);
    // Simulate stale persisted task still claiming Running: filtered_active_transfers must NOT resurrect it.
    app.transfers
        .persisted_tasks
        .get_mut(&active_id)
        .expect("task")
        .state = TransferState::Running;
    assert!(app.filtered_active_transfers().is_empty());
}

#[test]
fn history_details_show_errors_and_toggle_on_enter() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    // History detail pane shows error_summary and toggles on Enter.
    app.transfers.history[0].final_state = TransferState::Failed;
    app.transfers.history[0].error_summary = Some("network reset by peer".to_string());
    app.handle_key(key(KeyCode::Char('3')));
    let hist_txt = screen(&mut app, (100, 28)).join("\n");
    assert!(hist_txt.contains("Details"));
    assert!(hist_txt.contains("network reset by peer"));
    app.handle_key(key(KeyCode::Enter));
    assert!(!screen(&mut app, (100, 28)).join("\n").contains("Details"));
    app.handle_key(key(KeyCode::Enter));
}

#[test]
fn media_scroll_preserves_selection_when_chat_movement_is_a_noop() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    // Chats: mouse scroll over right-hand Media pane scrolls MediaList, and no-op chat movement preserves media_selected.
    let mut second_media = app.chats.dialogs[0].messages[0].clone();
    second_media.id = 11;
    app.chats.dialogs[0].messages.push(second_media);
    app.handle_key(key(KeyCode::Char('4')));
    draw(&mut app, (100, 28));
    let media_rect = app.hitboxes.secondary_list_area.expect("media hitbox");
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: media_rect.x + 1,
        row: media_rect.y,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(app.chats.focus, tdl_tui::ChatsPaneFocus::MediaList);
    assert_eq!(app.chats.media_selected, 1);
    assert_eq!(app.chats.selected, 0);
    // Focus back to ChatsList and press 'k' at row 0 -> chats_selected unchanged, so media_selected stays 1.
    app.handle_key(key(KeyCode::Char('h')));
    app.handle_key(key(KeyCode::Char('k')));
    assert_eq!(app.chats.media_selected, 1);
}

#[test]
fn cached_chats_show_a_refresh_error_without_discarding_dialogs() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    // Cached Chats refresh error preserves dialogs, marks title [!], and surfaces status banner.
    app.handle_key(key(KeyCode::Char('4')));
    app.apply_worker_update(WorkerUpdate::DialogsLoaded {
        namespace: Namespace::default(),
        dialogs: Vec::new(),
        error: Some("dc timeout".to_string()),
    });
    assert_eq!(app.chats.dialogs.len(), 2);
    assert!(
        app.status
            .as_ref()
            .is_some_and(|s| s.is_error && s.message.contains("dc timeout"))
    );
    assert!(
        screen(&mut app, (80, 24))
            .join("\n")
            .contains("Chats [!] 2")
    );
}

mod accounts;
