use super::*;

#[test]
fn keybindings_mouse_help_filter_chats_and_accounts_interactions() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));

    // Render initial header so mouse tab hitboxes are populated.
    let backend = TestBackend::new(100, 28);
    let mut terminal = Terminal::new(backend).expect("term");
    terminal.draw(|f| render(f, &mut app)).expect("draw");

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
    terminal.draw(|f| render(f, &mut app)).expect("draw help");
    let help_text = buffer_lines(terminal.backend().buffer()).join("\n");
    assert!(help_text.contains("Help"));
    assert!(help_text.contains("Keyboard"));
    assert!(help_text.contains("Quit"));
    // On a short terminal the overlay clips, but the exit keys must stay visible.
    let mut short = Terminal::new(TestBackend::new(60, 10)).expect("short term");
    short
        .draw(|f| render(f, &mut app))
        .expect("draw short help");
    let short_text = buffer_lines(short.backend().buffer()).join("\n");
    assert!(short_text.contains("close Help") && short_text.contains("Quit"));
    terminal.draw(|f| render(f, &mut app)).expect("redraw help");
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
    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).expect("term");

    // Queue view: p/r/x emit PauseTask / ResumeTask / CancelTask.
    app.handle_key(key(KeyCode::Char('2')));
    assert_eq!(app.active_view, TuiView::Queue);
    terminal.draw(|f| render(f, &mut app)).expect("draw queue");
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
    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw accounts");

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
    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw tdata modal");
    let modal_text = buffer_lines(terminal.backend().buffer()).join("\n");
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
fn tui_audit_regressions_chats_refresh_detail_toggle_overlay_paste_and_tdata_passcode() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).expect("term");

    // 1. Transfers & Queue: Enter toggles detail pane visibly off and back on.
    terminal.draw(|f| render(f, &mut app)).expect("draw1");
    assert!(
        buffer_lines(terminal.backend().buffer())
            .join("\n")
            .contains("Details")
    );
    app.handle_key(key(KeyCode::Enter));
    terminal.draw(|f| render(f, &mut app)).expect("draw2");
    assert!(
        !buffer_lines(terminal.backend().buffer())
            .join("\n")
            .contains("Details"),
        "Enter must collapse Transfers detail pane"
    );
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Char('2')));
    terminal.draw(|f| render(f, &mut app)).expect("draw queue");
    assert!(
        buffer_lines(terminal.backend().buffer())
            .join("\n")
            .contains("Details")
    );
    app.handle_key(key(KeyCode::Enter));
    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw queue collapsed");
    assert!(
        !buffer_lines(terminal.backend().buffer())
            .join("\n")
            .contains("Details")
    );

    // 2. Chats: pressing 'R' triggers LoadDialogs and sets dialogs_loading.
    app.handle_key(key(KeyCode::Char('4')));
    app.chats.dialogs_error = Some("temporary offline".to_string());
    let refresh_cmd = app.handle_key(key(KeyCode::Char('R')));
    assert!(matches!(refresh_cmd, Some(UiCommand::LoadDialogs)));
    assert!(app.chats.dialogs_loading);
    assert!(app.chats.dialogs_error.is_none());

    // 3. Accounts: Enter on already-active namespace does not emit SwitchNamespace.
    app.handle_key(key(KeyCode::Char('6')));
    assert_eq!(app.accounts.selected, 0);
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());

    // 4. AuthModal renders above Help overlay even if both flags are set, and accepts Paste.
    app.show_help = true;
    app.auth.modal = Some(tdl_tui::AuthModal::PhoneInput {
        phone: String::new(),
    });
    assert!(app.handle_paste("+1555\n0199"));
    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw auth over help");
    let frame_txt = buffer_lines(terminal.backend().buffer()).join("\n");
    assert!(frame_txt.contains("Sign in"));
    assert!(frame_txt.contains("+1555 0199"));
    app.show_help = false;
    app.handle_key(key(KeyCode::Esc));

    // 5. TdataImport allows typing '?' in passcode; F2 triggers InspectTdata.
    // (the signed-in active namespace refuses import, so exercise as unauthenticated)
    clear_active_profile(&mut app);
    app.handle_key(key(KeyCode::Char('i')));
    app.handle_key(key(KeyCode::Tab));
    assert!(app.handle_key(key(KeyCode::Char('?'))).is_none());
    assert!(app.handle_paste("pass!"));
    assert!(matches!(
        app.handle_key(key(KeyCode::F(2))),
        Some(UiCommand::InspectTdata { ref passcode, .. }) if passcode.as_slice() == b"?pass!"
    ));
    app.handle_key(key(KeyCode::Esc));

    // 6. Ultra-narrow (<30 cols) terminal still displays active filter bar.
    app.handle_key(key(KeyCode::Char('/')));
    app.handle_key(key(KeyCode::Char('w')));
    let mut narrow = Terminal::new(TestBackend::new(24, 10)).expect("narrow");
    narrow.draw(|f| render(f, &mut app)).expect("draw narrow");
    assert!(
        buffer_lines(narrow.backend().buffer())
            .join("\n")
            .contains("/ w▏")
    );
}

#[test]
fn tui_deep_audit_regressions_modifiers_filter_status_isolation_errors_and_mouse() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).expect("term");

    // 1. Normal mode ignores Ctrl/Alt-modified character shortcuts (except Ctrl+C -> Quit).
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL))
            .is_none()
    );
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL))
            .is_none()
    );
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
            .is_none()
    );
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL))
            .is_none()
    );
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT))
            .is_none()
    );
    assert!(matches!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(UiCommand::Quit)
    ));

    // 2. Active filter_query does NOT suppress footer StatusBanner errors/messages.
    app.filter_query = "work".to_string();
    app.apply_engine_event(EngineEvent::Error {
        task_id: None,
        message: "auth failed".to_string(),
        retryable: false,
    });
    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw filter+status");
    let footer_frame = buffer_lines(terminal.backend().buffer()).join("\n");
    assert!(
        footer_frame.contains("/work   ✗ auth failed"),
        "expected combined filter+error footer, got:\n{footer_frame}"
    );
    app.filter_query.clear();

    // 3. Transfer >100% clamps to 100%, and TaskStateChanged to Paused zeroes speed & prevents stale resurrection.
    let active_id = app.filtered_active_transfers()[0].task_id;
    app.transfers
        .live_snapshots
        .get_mut(&active_id)
        .expect("snap")
        .bytes_done = 15_000;
    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw clamped pct");
    let pct_frame = buffer_lines(terminal.backend().buffer()).join("\n");
    assert!(pct_frame.contains("100%"));
    assert!(!pct_frame.contains("150%"));

    // An unfinished transfer one byte short never reads 100% (the CLI rounds down too).
    let snap = app
        .transfers
        .live_snapshots
        .get_mut(&active_id)
        .expect("snap");
    snap.bytes_done = snap.total_bytes - 1;
    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw almost done");
    let almost_frame = buffer_lines(terminal.backend().buffer()).join("\n");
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

    // 4. History detail pane shows error_summary and toggles on Enter.
    app.transfers.history[0].final_state = TransferState::Failed;
    app.transfers.history[0].error_summary = Some("network reset by peer".to_string());
    app.handle_key(key(KeyCode::Char('3')));
    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw history");
    let hist_txt = buffer_lines(terminal.backend().buffer()).join("\n");
    assert!(hist_txt.contains("Details"));
    assert!(hist_txt.contains("network reset by peer"));
    app.handle_key(key(KeyCode::Enter));
    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw history collapsed");
    assert!(
        !buffer_lines(terminal.backend().buffer())
            .join("\n")
            .contains("Details")
    );
    app.handle_key(key(KeyCode::Enter));

    // 5. Chats: mouse scroll over right-hand Media pane scrolls MediaList, and no-op chat movement preserves media_selected.
    let mut second_media = app.chats.dialogs[0].messages[0].clone();
    second_media.id = 11;
    app.chats.dialogs[0].messages.push(second_media);
    app.handle_key(key(KeyCode::Char('4')));
    terminal.draw(|f| render(f, &mut app)).expect("draw chats");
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

    // 6. Accounts renders accounts_error visibly, and switch_namespace purges rate_limits & pool_telemetry.
    app.apply_engine_event(EngineEvent::RateLimitWait {
        task_id: None,
        dc_id: Some(2),
        peer_id: Some(987_654_321),
        wait_seconds: 30,
        premium: false,
        kind: RateLimitKind::FloodWait,
        until_ms: 50_000,
    });
    app.accounts.error = Some("keyring locked".to_string());
    app.handle_key(key(KeyCode::Char('6')));
    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw accounts err");
    assert!(
        buffer_lines(terminal.backend().buffer())
            .join("\n")
            .contains("keyring locked")
    );

    let _ = app.switch_namespace(Namespace::new("work").expect("work"));
    assert!(app.network.rate_limits.is_empty());
    assert_eq!(app.network.pool_telemetry.total_lanes, 0);
    assert!(app.network.ntp_offset_ms.is_none());
    assert!(app.accounts.error.is_none());
    assert_eq!(app.network.throughput_history.len(), 1);
    assert_eq!(app.network.throughput_history[0], 0);
}

#[test]
fn tui_round3_audit_regressions_input_tail_qr_wrap_ns_race_and_cached_dialogs_err() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("term");

    // 1. Long TdataImport path and narrow filter keep trailing text & cursor '_' visible.
    // (the signed-in active namespace refuses import, so exercise as unauthenticated)
    clear_active_profile(&mut app);
    app.handle_key(key(KeyCode::Char('6')));
    app.apply_engine_event(EngineEvent::Error {
        task_id: None,
        message: "stale prior error".to_string(),
        retryable: false,
    });
    app.handle_key(key(KeyCode::Char('i')));
    assert!(
        app.status.is_none(),
        "opening auth modal must clear stale status banner"
    );
    let long_path =
        "/Users/alice/Library/Application Support/Telegram Desktop/very/long/path/final_tdata_dir";
    assert!(app.handle_paste(long_path));
    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw long tdata path");
    let tdata_frame = buffer_lines(terminal.backend().buffer()).join("\n");
    assert!(tdata_frame.contains("Import Telegram Desktop"));
    assert!(
        tdata_frame.contains("final_tdata_dir▏"),
        "long input must scroll left so tail & cursor stay visible:\n{tdata_frame}"
    );
    app.handle_key(key(KeyCode::Esc));

    // Narrow filter tail keeps cursor & end of query visible.
    app.handle_key(key(KeyCode::Char('/')));
    assert!(app.handle_paste("abcdefghijklmnopqrstuvwxyz_end"));
    let mut narrow = Terminal::new(TestBackend::new(24, 10)).expect("narrow");
    narrow
        .draw(|f| render(f, &mut app))
        .expect("draw narrow filter tail");
    let narrow_frame = buffer_lines(narrow.backend().buffer()).join("\n");
    assert!(
        narrow_frame.contains("_end▏"),
        "narrow filter must keep trailing chars and cursor visible:\n{narrow_frame}"
    );
    app.handle_key(key(KeyCode::Esc));

    // 2. QR Login: failed start updates status & surfaces error inside modal even on short terminal (height < 14),
    //    Enter retries LoginQrStart when url is empty, and long tg://login URL wraps completely without truncation.
    clear_active_profile(&mut app);
    let Some(UiCommand::LoginQrStart { req_id }) = app.handle_key(key(KeyCode::Char('Q'))) else {
        panic!("expected LoginQrStart");
    };
    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: Namespace::default(),
        req_id,
        message: "QR login start failed: network down".to_string(),
    });
    let mut short_term = Terminal::new(TestBackend::new(60, 11)).expect("short");
    short_term
        .draw(|f| render(f, &mut app))
        .expect("draw short qr err");
    let short_qr = buffer_lines(short_term.backend().buffer()).join("\n");
    assert!(
        short_qr.contains("network down"),
        "modal must display error directly when footer is hidden:\n{short_qr}"
    );
    let Some(UiCommand::LoginQrStart { req_id: retry_req }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("Enter on empty QR url must retry LoginQrStart");
    };

    let full_qr_url = "tg://login?token=ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijk";
    app.apply_worker_update(WorkerUpdate::AuthQrStep {
        namespace: Namespace::default(),
        req_id: retry_req,
        step: tdl_engine::QrStepOutcome::Token {
            login_url: zeroize::Zeroizing::new(full_qr_url.to_string()),
            expires_unix: 1_800_000_000,
        },
    });
    let mut med_term = Terminal::new(TestBackend::new(50, 16)).expect("med");
    med_term
        .draw(|f| render(f, &mut app))
        .expect("draw wrapped qr url");
    let qr_frame = buffer_lines(med_term.backend().buffer()).join("\n");
    assert!(
        qr_frame.contains("tg://login?token=") && qr_frame.contains("ghijk"),
        "QR URL must wrap intact without truncating token suffix:\n{qr_frame}"
    );
    assert!(matches!(
        app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::LoginQrStep { .. })
    ));
    app.handle_key(key(KeyCode::Esc));

    // 3. PhoneInput ignores Enter when empty and TdataImport supports Shift+Tab (BackTab).
    app.handle_key(key(KeyCode::Char('c')));
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    app.handle_key(key(KeyCode::Esc));
    app.handle_key(key(KeyCode::Char('i')));
    app.handle_key(key(KeyCode::BackTab));
    assert!(matches!(
        app.auth.modal,
        Some(tdl_tui::AuthModal::TdataImport {
            editing_passcode: true,
            ..
        })
    ));
    app.handle_key(key(KeyCode::Esc));

    // 4. Cached Chats refresh error preserves dialogs, marks title [!], and surfaces status banner.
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
    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw chats err marker");
    assert!(
        buffer_lines(terminal.backend().buffer())
            .join("\n")
            .contains("Chats [!] 2")
    );

    // 5. Namespace switch drops stale un-namespaced pool/rate-limit updates until new namespace confirms.
    let ns_work = Namespace::new("work").expect("work");
    let _ = app.switch_namespace(ns_work.clone());
    let switched_status = app.status.as_ref().expect("switch status").message.clone();
    app.apply_worker_update(WorkerUpdate::StatusBanner {
        namespace: Namespace::default(),
        is_error: true,
        message: "stale private filename".to_string(),
    });
    assert_eq!(
        app.status.as_ref().expect("status").message,
        switched_status,
        "a banner from the previous namespace must not leak into the pending switch"
    );
    app.apply_engine_event(EngineEvent::RateLimitWait {
        task_id: None,
        dc_id: Some(2),
        peer_id: Some(111_222_333),
        wait_seconds: 20,
        premium: false,
        kind: RateLimitKind::FloodWait,
        until_ms: 90_000,
    });
    app.apply_worker_update(WorkerUpdate::EngineSnapshot(Box::new(
        tdl_engine::EngineSnapshot {
            tasks: Vec::new(),
            pool: DcPoolTelemetry {
                total_lanes: 8,
                ..DcPoolTelemetry::default()
            },
        },
    )));
    assert!(
        app.network.rate_limits.is_empty(),
        "stale RateLimitWait must be ignored while switch is pending"
    );
    assert_eq!(
        app.network.pool_telemetry.total_lanes, 0,
        "stale pool telemetry must be ignored while switch is pending"
    );

    // Once a `work`-tagged update arrives, subsequent updates are accepted normally.
    app.apply_worker_update(WorkerUpdate::NetworkMetricsLoaded {
        namespace: ns_work.clone(),
        pool: DcPoolTelemetry {
            total_lanes: 3,
            ..DcPoolTelemetry::default()
        },
        ntp_offset_ms: Some(5),
    });
    assert_eq!(app.network.pool_telemetry.total_lanes, 3);
    app.apply_worker_update(WorkerUpdate::StatusBanner {
        namespace: ns_work,
        is_error: false,
        message: "new account ready".to_string(),
    });
    assert!(
        app.status
            .as_ref()
            .is_some_and(|status| !status.is_error && status.message == "new account ready")
    );
    app.apply_engine_event(EngineEvent::RateLimitWait {
        task_id: None,
        dc_id: Some(4),
        peer_id: Some(444),
        wait_seconds: 5,
        premium: false,
        kind: RateLimitKind::FloodWait,
        until_ms: 95_000,
    });
    assert_eq!(app.network.rate_limits.len(), 1);
}
