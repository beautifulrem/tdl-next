use std::collections::HashMap;
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Color;
use tdl_core::text::display_width;
use tdl_core::{
    ChunkBitmap, MediaDescriptor, Namespace, OriginRef, PeerIdKind, PeerRefData, TransferId,
    TransferKind, TransferState, TransferTask,
};
use tdl_engine::{
    AccountSummary, DcCooldownInfo, DcPoolTelemetry, EngineEvent, RateLimitKind,
    TaskProgressSnapshot,
};
use tdl_protocol::{
    AppConfigHints, DialogSummary, FileLocation, ForumTopicSummary, MediaSummary, MessageSummary,
};
use tdl_storage::{NamespaceRecord, TransferHistoryEntry};
use tdl_tui::{
    ChatEntry, TuiApp, TuiColorMode, TuiConfig, TuiTheme, TuiView, UiCommand, UpdateOffer,
    UpdatePhase, WorkerUpdate, render,
};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn buffer_lines(buf: &Buffer) -> Vec<String> {
    let area = buf.area;
    let mut lines = Vec::with_capacity(usize::from(area.height));
    for y in 0..area.height {
        let mut row = String::new();
        for x in 0..area.width {
            let sym = buf[(x, y)].symbol();
            // Skip zero-width continuation placeholder cells after wide chars.
            if !sym.is_empty() {
                row.push_str(sym);
            }
        }
        lines.push(row);
    }
    lines
}

fn assert_layout_invariants(buf: &Buffer, expected_view: TuiView) {
    let lines = buffer_lines(buf);
    let cols = usize::from(buf.area.width);
    let combined = lines.join("\n");

    assert!(
        !combined.contains('\u{FFFD}'),
        "found replacement char in buffer at {}x{}:\n{combined}",
        buf.area.width,
        buf.area.height
    );
    assert!(!combined.to_ascii_lowercase().contains("underflow"));
    assert!(!combined.to_ascii_lowercase().contains("overflow"));

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        assert!(
            !matches!(trimmed, "│" | "║" | "╮" | "╯" | "┐" | "┘" | "├" | "┤"),
            "orphan border char at row {idx} ({}x{}): {line:?}",
            buf.area.width,
            buf.area.height
        );
        if trimmed.starts_with('│') {
            assert!(
                trimmed.chars().count() >= 2 && trimmed.ends_with('│'),
                "unclosed vertical border at row {idx} ({}x{}): {line:?}",
                buf.area.width,
                buf.area.height
            );
        }
    }

    if cols >= 30 {
        let kw = expected_view.title();
        assert!(
            lines.iter().any(|ln| ln.contains(kw)),
            "expected active view keyword '{kw}' intact on a single row at {}x{}:\n{combined}",
            buf.area.width,
            buf.area.height
        );
    }
}

fn fixed_id(n: u8) -> TransferId {
    format!("00000000-0000-4000-8000-0000000000{n:02x}")
        .parse()
        .expect("transfer id")
}

fn clear_active_profile(app: &mut TuiApp) {
    let account = app
        .accounts
        .entries
        .iter_mut()
        .find(|entry| entry.namespace == app.active_namespace)
        .expect("active account");
    account.authenticated = false;
    account.user_id = None;
    account.username = None;
}

fn seed_rich_app(theme: TuiTheme) -> TuiApp {
    let mut app = TuiApp::new(TuiConfig::default(), theme);
    let ns_default = Namespace::default();
    let ns_work = Namespace::new("work").expect("ns");

    // Fixed ids keep the rows' order and labels the same on every run.
    let tid1 = fixed_id(1);
    let tid2 = fixed_id(2);

    let mut task1 = TransferTask::new(ns_default.clone(), TransferKind::Download, 10_000, 1_000);
    task1.id = tid1;
    task1.state = TransferState::Running;
    task1.destination = Some(PathBuf::from("downloads/中文文件_テスト.mp4"));
    task1.media = Some(MediaDescriptor {
        file_name: Some("中文文件_テスト.mp4".to_string()),
        mime_type: Some("video/mp4".to_string()),
        size: Some(10_000),
        location: FileLocation::Document {
            dc_id: 2,
            id: 11,
            access_hash: 22,
            file_reference: vec![1, 2],
            thumb_size: None,
        },
        origin: OriginRef::Message {
            peer: PeerRefData {
                id: 2001,
                kind: PeerIdKind::Channel,
                access_hash: Some(99),
            },
            message_id: 1,
        },
    });

    let mut task2 = TransferTask::new(ns_default.clone(), TransferKind::Download, 8_192, 900);
    task2.id = tid2;
    task2.state = TransferState::Paused;
    task2.destination = Some(PathBuf::from("downloads/测试文档_emoji_🚀.mp4"));
    let mut bm = ChunkBitmap::new(8_192);
    bm.mark_range_done(0, 4_096);
    task2.bitmap = bm;

    app.transfers.persisted_tasks.insert(tid1, task1);
    app.transfers.persisted_tasks.insert(tid2, task2);

    app.apply_engine_event(EngineEvent::TransferProgress(TaskProgressSnapshot {
        task_id: tid1,
        namespace: ns_default.clone(),
        kind: TransferKind::Download,
        state: TransferState::Running,
        bytes_done: 5_000,
        total_bytes: 10_000,
        chunks_done: 5,
        total_chunks: 10,
        bytes_per_sec: 2_048_000,
        eta_seconds: Some(12),
        active_workers: 3,
        target_workers: 4,
        updated_at_ms: 1_500,
    }));

    app.transfers.history.push(TransferHistoryEntry {
        id: 1,
        task_id: fixed_id(3),
        namespace: ns_default.clone(),
        kind: TransferKind::Download,
        final_state: TransferState::Completed,
        destination: Some(PathBuf::from("downloads/日本語テスト_한국어_資料.bin")),
        total_bytes: 1_048_576,
        duration_ms: 4_200,
        completed_at_ms: 1_700_000_500,
        error_summary: None,
    });

    let peer1 = PeerRefData {
        id: 2001,
        kind: PeerIdKind::Channel,
        access_hash: Some(101),
    };
    let peer2 = PeerRefData {
        id: 2002,
        kind: PeerIdKind::Channel,
        access_hash: Some(102),
    };
    app.chats.dialogs = vec![
        ChatEntry {
            dialog: DialogSummary {
                peer: peer1.clone(),
                title: "Test Channel 测试频道".to_string(),
                username: Some("testchannel".to_string()),
                is_forum: true,
                is_broadcast: true,
                is_megagroup: false,
                noforwards: false,
            },
            topics: vec![ForumTopicSummary {
                id: 1,
                title: "Releases 发布".to_string(),
            }],
            messages: vec![MessageSummary {
                id: 10,
                peer: peer1.clone(),
                from_id: None,
                reply_to_msg_id: None,
                reply_to_top_id: None,
                grouped_id: None,
                date: 1_700_000_100,
                text: "media".to_string(),
                media: Some(MediaSummary {
                    file_name: Some("中文媒體_テスト.bin".to_string()),
                    mime_type: Some("application/octet-stream".to_string()),
                    size: Some(4096),
                    location: FileLocation::Document {
                        dc_id: 1,
                        id: 500,
                        access_hash: 600,
                        file_reference: vec![9],
                        thumb_size: None,
                    },
                    origin: OriginRef::Message {
                        peer: peer1,
                        message_id: 10,
                    },
                    video_meta: None,
                    audio_meta: None,
                }),
                views: None,
                forwards: None,
                mentioned: false,
                silent: false,
                from_scheduled: false,
                pinned: false,
                noforwards: false,
                entities: Vec::new(),
            }],
            scanned: 0,
            next_before: None,
            loaded: true,
            loading: false,
            error: None,
        },
        ChatEntry {
            dialog: DialogSummary {
                peer: peer2,
                title: "日本語テスト_한국어_資料".to_string(),
                username: Some("cjkchannel".to_string()),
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
            loading: false,
            error: None,
        },
    ];

    app.network.pool_telemetry = DcPoolTelemetry {
        total_lanes: 4,
        total_in_flight: 2,
        lanes_per_dc: HashMap::from([(1, 2), (2, 2)]),
        media_only_dcs: vec![2],
        active_cooldowns: vec![DcCooldownInfo {
            dc_id: Some(2),
            peer_id: None,
            kind: RateLimitKind::FloodWait,
            until_ms: 9_999,
            remaining_seconds: 5,
        }],
        app_hints: AppConfigHints {
            small_queue_max_active_operations_count: 5,
            large_queue_max_active_operations_count: 2,
        },
    };
    app.network.ntp_offset_ms = Some(-12);
    app.on_tick();

    app.apply_worker_update(WorkerUpdate::AccountsLoaded {
        revisions: Default::default(),
        accounts: vec![
            AccountSummary {
                namespace: ns_default.clone(),
                app_kind: "builtin".to_string(),
                api_id: Some(15_055_931),
                home_dc: 1,
                user_id: Some(10001),
                username: Some("alice".to_string()),
                first_name: Some("Alice".to_string()),
                last_name: None,
                is_bot: false,
                updated_at_ms: 1_000,
            },
            AccountSummary {
                namespace: ns_work.clone(),
                app_kind: "desktop".to_string(),
                api_id: Some(2040),
                home_dc: 2,
                user_id: Some(10002),
                username: Some("bob".to_string()),
                first_name: Some("Bob".to_string()),
                last_name: None,
                is_bot: false,
                updated_at_ms: 2_000,
            },
        ],
        namespaces: vec![
            NamespaceRecord::new(ns_default, "builtin", Some(15_055_931), 1, 1_000),
            NamespaceRecord::new(ns_work, "desktop", Some(2040), 2, 2_000),
        ],
        error: None,
    });

    app
}

#[test]
fn all_six_views_render_distinctly_and_resize_cjk_safely() {
    let sizes = [(24, 10), (30, 12), (44, 18), (48, 20), (80, 24), (160, 48)];
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));

    let mut frames_at_100x30 = Vec::new();
    for view in TuiView::ALL {
        app.set_view(view);
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &mut app)).expect("draw");
        let text = buffer_lines(terminal.backend().buffer()).join("\n");
        assert!(text.contains(view.title()));
        frames_at_100x30.push(text);
    }
    let unique: std::collections::HashSet<&String> = frames_at_100x30.iter().collect();
    assert_eq!(unique.len(), 6);

    for (w, h) in sizes {
        for view in TuiView::ALL {
            app.set_view(view);
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).expect("terminal");
            terminal.draw(|f| render(f, &mut app)).expect("draw");
            assert_layout_invariants(terminal.backend().buffer(), view);
        }
    }

    // Ultra-tiny boundary must never panic or underflow.
    let tiny_backend = TestBackend::new(3, 2);
    let mut tiny_term = Terminal::new(tiny_backend).expect("tiny");
    tiny_term.draw(|f| render(f, &mut app)).expect("draw tiny");
}

#[test]
fn no_color_mono_emits_zero_colors_and_color_mode_never_paints_backgrounds() {
    let mono_theme = TuiTheme::from_mode(TuiColorMode::detect_from_env(|k| match k {
        "NO_COLOR" => Some("1".to_string()),
        "TERM" => Some("xterm-256color".to_string()),
        _ => None,
    }));
    assert_eq!(mono_theme.color_mode, TuiColorMode::Mono);

    let mut app = seed_rich_app(mono_theme);
    for view in TuiView::ALL {
        app.set_view(view);
        let backend = TestBackend::new(90, 26);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &mut app)).expect("draw");
        for cell in &terminal.backend().buffer().content {
            assert_eq!(
                cell.fg,
                Color::Reset,
                "Mono mode leaked fg color on {view:?}"
            );
            assert_eq!(
                cell.bg,
                Color::Reset,
                "Mono mode leaked bg color on {view:?}"
            );
        }
    }

    // Help overlay under Mono must also emit zero colors.
    app.show_help = true;
    let backend = TestBackend::new(90, 26);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal.draw(|f| render(f, &mut app)).expect("draw help");
    for cell in &terminal.backend().buffer().content {
        assert_eq!(cell.fg, Color::Reset);
        assert_eq!(cell.bg, Color::Reset);
    }

    // Color mode sticks to named ANSI colors and never paints a background,
    // whatever COLORTERM advertises, so it follows dark and light themes alike.
    let ansi_theme = TuiTheme::from_mode(TuiColorMode::detect_from_env(|k| match k {
        "TERM" => Some("xterm-256color".to_string()),
        "COLORTERM" => Some("truecolor".to_string()),
        _ => None,
    }));
    assert_eq!(ansi_theme.color_mode, TuiColorMode::Color);
    let mut ansi_app = seed_rich_app(ansi_theme);
    for view in TuiView::ALL {
        ansi_app.set_view(view);
        let backend = TestBackend::new(90, 26);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &mut ansi_app)).expect("draw");
        for cell in &terminal.backend().buffer().content {
            assert!(!matches!(cell.fg, Color::Indexed(_) | Color::Rgb(_, _, _)));
            assert_eq!(cell.bg, Color::Reset, "painted background on {view:?}");
        }
    }
}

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
    assert!(app.chats.dialogs[0].loading);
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
fn bidi_controls_and_zwj_emoji_are_safe_in_rendered_buffers() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    let nasty =
        "\u{202E}fdp.exe\u{202C}_\u{2066}rtl\u{2069}_\u{200E}l\u{200F}r\u{061C}_👨‍👩‍👧‍👦_family_🏳️‍🌈_👩🏽‍🔬";

    for task in app.transfers.persisted_tasks.values_mut() {
        task.destination = Some(PathBuf::from(format!("downloads/{nasty}")));
        task.last_error = Some(nasty.to_string());
        if let Some(ref mut media) = task.media {
            media.file_name = Some(nasty.to_string());
        }
    }
    for item in &mut app.transfers.history {
        item.destination = Some(PathBuf::from(format!("downloads/{nasty}")));
        item.error_summary = Some(nasty.to_string());
    }
    for chat in &mut app.chats.dialogs {
        chat.dialog.title = nasty.to_string();
        for msg in &mut chat.messages {
            if let Some(ref mut media) = msg.media {
                media.file_name = Some(nasty.to_string());
            }
        }
    }
    app.network.error = Some(nasty.to_string());
    app.accounts.error = Some(nasty.to_string());
    for acc in &mut app.accounts.entries {
        acc.username = Some(format!("\x1b[31m{nasty}\x1b[0m"));
        acc.app_kind = nasty.to_string();
    }
    app.apply_engine_event(EngineEvent::Error {
        task_id: None,
        message: nasty.to_string(),
        retryable: false,
    });

    for (w, h) in [(24, 10), (30, 12), (48, 20), (80, 24), (160, 40)] {
        for view in TuiView::ALL {
            app.set_view(view);
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).expect("term");
            terminal.draw(|f| render(f, &mut app)).expect("draw");
            assert_layout_invariants(terminal.backend().buffer(), view);
            for cell in &terminal.backend().buffer().content {
                for ch in cell.symbol().chars() {
                    assert!(
                        !matches!(
                            ch,
                            '\u{061C}'
                                | '\u{200E}'
                                | '\u{200F}'
                                | '\u{202A}'..='\u{202E}'
                                | '\u{2066}'..='\u{2069}'
                        ),
                        "bidi char {ch:?} leaked into buffer at {w}x{h} view {view:?}"
                    );
                }
            }
            let rendered = buffer_lines(terminal.backend().buffer()).join("\n");
            assert!(
                !rendered.contains("\u{200D}…"),
                "dangling ZWJ ellipsis leaked at {w}x{h} view {view:?}: {rendered}"
            );
        }
    }
}

#[test]
fn network_view_scrolling_reaches_bottom_empty_and_populated() {
    // 1. Empty lanes_per_dc with network_error -> 3 rendered lines (DC Pool, NTP Offset, Diagnostics warning)
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Color),
    );
    app.set_view(TuiView::Network);
    app.network.error = Some("offline warning".to_string());
    assert_eq!(app.network_line_count(), 3);

    // Height 9 (< 12 so no sparkline, inner_h = 5 with header+footer, or let's use height=6 without footer -> inner_h = 3; wait: 2 rows header+body border -> inner_h = 2)
    let backend = TestBackend::new(60, 6);
    let mut terminal = Terminal::new(backend).expect("term");
    app.handle_key(key(KeyCode::Char('G')));
    assert_eq!(app.network.selected, 2);
    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw net empty");
    let frame_text = buffer_lines(terminal.backend().buffer()).join("\n");
    assert!(
        frame_text.contains("Warning  offline warning"),
        "expected bottom diagnostic row visible on G: {frame_text}"
    );

    // 2. Populated lanes_per_dc + cooldown + rate_limit
    let mut rich = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    rich.set_view(TuiView::Network);
    rich.apply_engine_event(EngineEvent::RateLimitWait {
        task_id: None,
        dc_id: Some(1),
        peer_id: None,
        wait_seconds: 15,
        premium: false,
        kind: RateLimitKind::FloodWait,
        until_ms: 12_000,
    });
    // 2 (DC Pool, NTP) + 0 (no doctor/error) + 2 (DC 1, DC 2) + 1 (cooldown) + 1 (rate_limit) = 6 lines
    assert_eq!(rich.network_line_count(), 6);
    rich.handle_key(key(KeyCode::Char('G')));
    assert_eq!(rich.network.selected, 5);

    let backend2 = TestBackend::new(80, 10);
    let mut terminal2 = Terminal::new(backend2).expect("term2");
    terminal2
        .draw(|f| render(f, &mut rich))
        .expect("draw net populated");
    let pop_text = buffer_lines(terminal2.backend().buffer()).join("\n");
    assert!(
        pop_text.contains("flood wait 15s"),
        "expected bottom RateLimit row visible on G: {pop_text}"
    );
}

#[test]
fn chats_enter_ignores_duplicate_when_loading_and_tasks_loaded_syncs_snapshots() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    app.set_view(TuiView::Chats);

    // First Enter triggers LoadChatMedia and sets entry.loading = true.
    let first = app.handle_key(key(KeyCode::Enter));
    assert!(matches!(first, Some(UiCommand::LoadChatMedia { .. })));
    assert!(app.chats.dialogs[0].loading);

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

#[test]
fn qr_modal_renders_scannable_qr_and_countdown() {
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Color),
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("time")
        .as_secs() as i32;
    app.auth.modal = Some(tdl_tui::AuthModal::QrLogin {
        login_url: tdl_tui::Redacted::new("tg://login?token=TESTTOKEN".to_string()),
        expires_unix: now + 30,
        status: "Waiting for scan".to_string(),
    });
    let backend = TestBackend::new(100, 45);
    let mut terminal = Terminal::new(backend).expect("term");
    terminal.draw(|f| render(f, &mut app)).expect("draw");
    let text = buffer_lines(terminal.backend().buffer()).join("\n");
    assert!(
        text.contains('▀') || text.contains('▄') || text.contains('█'),
        "no QR blocks: {text}"
    );
    assert!(text.contains("expires in "), "no countdown: {text}");
    assert!(
        !text.contains("Expires unix"),
        "raw unix timestamp still rendered: {text}"
    );
}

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
    let mut terminal = Terminal::new(TestBackend::new(120, 20)).expect("terminal");
    terminal.draw(|f| render(f, &mut app)).expect("draw");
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
    terminal.draw(|f| render(f, &mut app)).expect("draw");
    let frame = buffer_lines(terminal.backend().buffer()).join("\n");
    assert!(
        frame.contains("Loading older") && frame.contains("#10"),
        "{frame}"
    );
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
    assert!(app.chats.dialogs[0].loading);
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
    let mut terminal = Terminal::new(TestBackend::new(120, 30)).expect("term");
    app.handle_key(key(KeyCode::Char('/')));
    assert!(app.handle_paste("testchannel"));
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Char('/')));
    for ch in "mp4".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    app.handle_key(key(KeyCode::Enter));
    terminal
        .draw(|f| render(f, &mut app))
        .expect("filtered media");
    let text = buffer_lines(terminal.backend().buffer()).join("\n");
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
    terminal
        .draw(|f| render(f, &mut app))
        .expect("empty filter");
    let text = buffer_lines(terminal.backend().buffer()).join("\n");
    assert!(text.contains("No matching files.") && text.contains("Test Channel"));
    assert!(app.handle_key(key(KeyCode::Char('d'))).is_none());
    app.set_view(TuiView::Queue);
    app.set_view(TuiView::Chats);
    app.handle_key(key(KeyCode::Right));
    assert!(matches!(app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::StartMediaDownload { message, .. }) if message.id == 10));
}

#[test]
fn chats_media_ids_use_dynamic_width_for_large_ids() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    app.chats.dialogs[0].messages[0].id = 1_234_567;
    app.set_view(TuiView::Chats);
    app.chats.focus = tdl_tui::ChatsPaneFocus::MediaList;
    let backend = TestBackend::new(120, 30);
    let mut terminal = Terminal::new(backend).expect("term");
    terminal.draw(|f| render(f, &mut app)).expect("draw");
    let text = buffer_lines(terminal.backend().buffer()).join("\n");
    assert!(
        text.contains("#1234567"),
        "large id was truncated or padded incorrectly: {text}"
    );
}

#[test]
fn tdata_modal_error_banner_wraps_instead_of_truncating() {
    use tdl_tui::StatusBanner;

    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).expect("terminal");

    app.handle_key(key(KeyCode::Char('6')));
    clear_active_profile(&mut app);
    app.handle_key(key(KeyCode::Char('i')));
    assert!(matches!(
        app.auth.modal,
        Some(tdl_tui::AuthModal::TdataImport { .. })
    ));

    // Long error well beyond the modal's inner width (~62 cols at width 100).
    let long_err = "tdata inspect failed: invalid engine input or configuration: \
                    tdata local key decryption failed for account idx=0: \
                    wrong passcode or corrupted key data file";
    app.status = Some(StatusBanner {
        is_error: true,
        message: long_err.to_string(),
    });

    terminal
        .draw(|f| render(f, &mut app))
        .expect("draw tdata modal with error");
    let lines = buffer_lines(terminal.backend().buffer());
    let joined = lines.join("\n");

    // The tail of the message must be visible — before the fix it was truncated away.
    assert!(
        joined.contains("wrong passcode"),
        "error tail must survive wrapping; buffer:\n{joined}"
    );
    // The message must span more than one line inside the modal.
    let err_lines = lines
        .iter()
        .filter(|l| l.contains("passcode") || l.contains("decryption") || l.contains("key data"))
        .count();
    assert!(
        err_lines >= 2,
        "expected wrapped error across >=2 lines, got {err_lines}; buffer:\n{joined}"
    );

    // Non-error banner content elsewhere unaffected: status error renders in modal only.
    app.handle_key(key(KeyCode::Esc));
}

/// FNV-1a over every cell's symbol and style, so any change to what is drawn shows up.
fn hash_frame(hash: &mut u64, buf: &Buffer) {
    for cell in &buf.content {
        let text = format!(
            "{}|{:?}|{:?}|{:?};",
            cell.symbol(),
            cell.fg,
            cell.bg,
            cell.modifier
        );
        for byte in text.bytes() {
            *hash ^= u64::from(byte);
            *hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
}

fn draw_into(hash: &mut u64, app: &mut TuiApp, (width, height): (u16, u16)) {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal.draw(|f| render(f, app)).expect("draw");
    hash_frame(hash, terminal.backend().buffer());
}

/// Seeded data plus the rows the detail panes and error lines need.
fn seed_golden_app(theme: TuiTheme) -> TuiApp {
    let mut app = seed_rich_app(theme);
    let mut failed = TransferTask::new(Namespace::default(), TransferKind::Upload, 4_096, 950);
    failed.id = fixed_id(4);
    failed.state = TransferState::Failed;
    failed.attempt = 2;
    failed.last_error = Some("FLOOD_WAIT_X\nretry later".to_string());
    app.transfers.persisted_tasks.insert(failed.id, failed);
    app.transfers.history.push(TransferHistoryEntry {
        id: 2,
        task_id: fixed_id(5),
        namespace: Namespace::default(),
        kind: TransferKind::Forward,
        final_state: TransferState::Failed,
        destination: None,
        total_bytes: 2_048,
        duration_ms: 61_000,
        completed_at_ms: 1_700_000_900,
        error_summary: Some("peer not found".to_string()),
    });
    app.network.rate_limits.push_back(tdl_tui::RateLimitRecord {
        dc_id: Some(2),
        peer_id: Some(2001),
        wait_seconds: 30,
        premium: false,
        kind: RateLimitKind::FloodWait,
    });
    app.network.error = Some("probe timed out".to_string());
    app
}

const GOLDEN_SIZES: [(u16, u16); 4] = [(120, 32), (80, 24), (40, 12), (24, 8)];

/// Frame hashes of every view, dialog and effect in each color mode, taken before the
/// render code was deduplicated. A change here is a visible change: when one is meant,
/// replace the table with the `actual` list the failure prints.
const GOLDEN: &[&str] = &[
    "mono/Transfers=7342fe36945f11c1",
    "mono/Queue=2830a74bf11883e1",
    "mono/History=bd6612111e4efad1",
    "mono/Chats=60a31c3b847207e6",
    "mono/Network=630fa54b1fb13e38",
    "mono/Accounts=342ea2a61a02bda3",
    "mono/overlays=58c3ae5610d9e8ee",
    "mono/update=7a64d3e0d8e4c998",
    "mono/splash=10e4513f4fde28f3",
    "mono/plasma=1e9704fc69805698",
    "mono/transition-toast-fireworks=db5bcb946e40b7b7",
    "color/Transfers=c180f7faf968e971",
    "color/Queue=c5b78af9459f5569",
    "color/History=feef4251dabfcfe1",
    "color/Chats=ca1158830350c0aa",
    "color/Network=446866ad5b0c7fa2",
    "color/Accounts=75bc33bc9239134d",
    "color/overlays=ffedc7efdb716816",
    "color/update=4ceb8d58b8dc5a4a",
    "color/splash=4f3518d331347201",
    "color/plasma=f4a7832ea7050970",
    "color/transition-toast-fireworks=cb73b45721646a14",
    "truecolor/Transfers=715263bd882e6225",
    "truecolor/Queue=ac09b0c0fc3f98c8",
    "truecolor/History=d522148fc08180de",
    "truecolor/Chats=f65927182e23703c",
    "truecolor/Network=7e993112978140b3",
    "truecolor/Accounts=01911315627ff76a",
    "truecolor/overlays=0e58a31cd88a1833",
    "truecolor/update=f5d4ed03accdf013",
    "truecolor/splash=f0113e3f40674345",
    "truecolor/plasma=1e8ae5775817d37c",
    "truecolor/transition-toast-fireworks=7aba01eaeeaab8c8",
];

#[test]
fn every_view_dialog_and_effect_draws_the_same_cells() {
    let modes = [
        ("mono", TuiTheme::from_mode(TuiColorMode::Mono)),
        ("color", TuiTheme::from_mode(TuiColorMode::Color)),
        (
            "truecolor",
            TuiTheme::from_mode(TuiColorMode::Color).with_truecolor(true),
        ),
    ];
    let mut actual = Vec::new();
    for (mode, theme) in &modes {
        for view in TuiView::ALL {
            let mut hash = 0xcbf2_9ce4_8422_2325;
            for size in GOLDEN_SIZES {
                let mut app = seed_golden_app(theme.clone());
                app.active_view = view;
                draw_into(&mut hash, &mut app, size);

                app.transfers.show_detail = true;
                app.chats.focus = tdl_tui::ChatsPaneFocus::MediaList;
                app.move_selection(1);
                draw_into(&mut hash, &mut app, size);

                app.chats.focus = tdl_tui::ChatsPaneFocus::ChatsList;
                app.filter_active = true;
                app.filter_query = "te".to_string();
                app.status = Some(tdl_tui::StatusBanner {
                    is_error: true,
                    message: "Download failed: disk full".to_string(),
                });
                draw_into(&mut hash, &mut app, size);
            }
            actual.push(format!("{mode}/{view:?}={hash:016x}"));
        }

        let mut hash = 0xcbf2_9ce4_8422_2325;
        let modals = [
            tdl_tui::AuthModal::PhoneInput {
                phone: "+1 555 0100".to_string(),
            },
            tdl_tui::AuthModal::CodeInput {
                token: tdl_protocol::CodeToken {
                    phone: "+1".to_string(),
                    phone_code_hash: "h".to_string(),
                },
                code: tdl_tui::Redacted::new("12345".to_string()),
            },
            tdl_tui::AuthModal::TdataImport {
                path: "/home/me/tdata".to_string(),
                passcode: tdl_tui::Redacted::new("secret".to_string()),
                editing_passcode: true,
                inspection: None,
                selected_account: 0,
            },
            tdl_tui::AuthModal::ConfirmLogout {
                namespace: Namespace::default(),
                revision: None,
            },
        ];
        for modal in modals {
            for size in GOLDEN_SIZES {
                let mut app = seed_golden_app(theme.clone());
                app.active_view = TuiView::Accounts;
                app.auth.modal = Some(modal.clone());
                draw_into(&mut hash, &mut app, size);
            }
        }
        for size in GOLDEN_SIZES {
            let mut app = seed_golden_app(theme.clone());
            app.show_help = true;
            draw_into(&mut hash, &mut app, size);
        }
        actual.push(format!("{mode}/overlays={hash:016x}"));

        let mut hash = 0xcbf2_9ce4_8422_2325;
        for command in [None, Some(CARGO_UPDATE)] {
            for size in GOLDEN_SIZES {
                let mut app = seed_golden_app(theme.clone());
                app.apply_worker_update(WorkerUpdate::UpdateAvailable(update_offer(command)));
                draw_into(&mut hash, &mut app, size);
                app.handle_key(key(KeyCode::Char('u')));
                draw_into(&mut hash, &mut app, size);
                if command.is_none() {
                    app.handle_key(key(KeyCode::Enter));
                    draw_into(&mut hash, &mut app, size);
                    app.apply_worker_update(WorkerUpdate::UpdateFailed {
                        version: "0.1.7".to_string(),
                        message: "checksum mismatch".to_string(),
                    });
                    draw_into(&mut hash, &mut app, size);
                    app.handle_key(key(KeyCode::Enter));
                    app.apply_worker_update(WorkerUpdate::UpdateInstalled {
                        version: "0.1.7".to_string(),
                    });
                    draw_into(&mut hash, &mut app, size);
                    app.handle_key(key(KeyCode::Esc));
                    draw_into(&mut hash, &mut app, size);
                }
            }
        }
        actual.push(format!("{mode}/update={hash:016x}"));

        let mut hash = 0xcbf2_9ce4_8422_2325;
        let mut app = TuiApp::new(TuiConfig::default(), theme.clone());
        app.enable_effects();
        // A fixed version, so a release bump does not change the frames.
        app.start_splash("v0.1.6");
        let mut at = 0;
        for ms in [
            0, 60, 200, 300, 450, 600, 760, 900, 1_000, 1_150, 1_230, 1_320, 1_450, 1_590,
        ] {
            app.advance_effects(std::time::Duration::from_millis(ms - at));
            at = ms;
            draw_into(&mut hash, &mut app, (100, 30));
        }
        actual.push(format!("{mode}/splash={hash:016x}"));

        let mut hash = 0xcbf2_9ce4_8422_2325;
        let mut app = TuiApp::new(TuiConfig::default(), theme.clone());
        app.enable_effects();
        draw_into(&mut hash, &mut app, (100, 30));
        for step in [250, 700, 1_300] {
            app.advance_effects(std::time::Duration::from_millis(step));
            draw_into(&mut hash, &mut app, (100, 30));
            draw_into(&mut hash, &mut app, (50, 16));
        }
        actual.push(format!("{mode}/plasma={hash:016x}"));

        let mut hash = 0xcbf2_9ce4_8422_2325;
        let mut app = seed_golden_app(theme.clone());
        app.enable_effects();
        draw_into(&mut hash, &mut app, (100, 30));
        app.handle_key(key(KeyCode::Char('2')));
        app.status = Some(tdl_tui::StatusBanner {
            is_error: false,
            message: "Queued 'clip.mp4'".to_string(),
        });
        for step in [0, 90, 120, 100] {
            app.advance_effects(std::time::Duration::from_millis(step));
            draw_into(&mut hash, &mut app, (100, 30));
        }
        app.apply_engine_event(EngineEvent::TaskStateChanged {
            task_id: fixed_id(1),
            from: Some(TransferState::Running),
            to: TransferState::Completed,
            reason: None,
            at_ms: 2_000,
        });
        if let Some(snap) = app.transfers.live_snapshots.get_mut(&fixed_id(1)) {
            snap.state = TransferState::Completed;
        }
        app.on_tick();
        for step in [0, 300, 500, 600] {
            app.advance_effects(std::time::Duration::from_millis(step));
            draw_into(&mut hash, &mut app, (100, 30));
        }
        actual.push(format!("{mode}/transition-toast-fireworks={hash:016x}"));
    }
    assert_eq!(actual, GOLDEN, "actual:\n{actual:#?}");
}

fn update_offer(command: Option<&str>) -> UpdateOffer {
    UpdateOffer {
        current: "0.1.6".to_string(),
        latest: "0.1.7".to_string(),
        release_url: "https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.7".to_string(),
        installed_with: if command.is_some() {
            "cargo install".to_string()
        } else {
            "release binary".to_string()
        },
        command: command.map(str::to_string),
    }
}

const CARGO_UPDATE: &str = "cargo install --locked --git https://github.com/beautifulrem/tdl-next.git --tag v0.1.7 tdl-cli";

fn draw(app: &mut TuiApp, (width, height): (u16, u16)) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal.draw(|f| render(f, app)).expect("draw");
    terminal.backend().buffer().clone()
}

fn screen(app: &mut TuiApp, size: (u16, u16)) -> Vec<String> {
    buffer_lines(&draw(app, size))
}

/// The banner sits between the view and the footer, and the dialog walks a self-updating
/// copy from the offer through the install to the restart it needs.
#[test]
fn update_banner_and_dialog_carry_an_install_through_to_the_restart() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
    let before = screen(&mut app, (80, 24));
    // No offer: `u` and `U` change nothing.
    assert!(app.handle_key(key(KeyCode::Char('u'))).is_none());
    assert!(app.handle_key(key(KeyCode::Char('U'))).is_none());
    assert!(!app.show_update);
    assert_eq!(screen(&mut app, (80, 24)), before);

    app.apply_worker_update(WorkerUpdate::UpdateAvailable(update_offer(None)));
    let buf = draw(&mut app, (80, 24));
    assert_layout_invariants(&buf, TuiView::Transfers);
    let lines = buffer_lines(&buf);
    assert!(lines[22].starts_with("↑ tdln 0.1.7 is available · you have 0.1.6"));
    assert!(lines[22].ends_with("u update   U dismiss"), "{lines:#?}");
    assert!(lines[23].starts_with("p pause") && lines[23].ends_with("? help"));
    assert_eq!(lines[0], before[0], "the header stays put");

    // `u` opens the dialog; it owns the keyboard, mouse and paste until closed.
    assert!(app.handle_key(key(KeyCode::Char('u'))).is_none());
    assert!(app.show_update);
    let text = screen(&mut app, (80, 24)).join("\n");
    for want in [
        "Update tdln",
        "release binary",
        "tdln 0.1.7 is available · you have 0.1.6",
        "Release notes",
        "https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.7",
        "Enter update now   s skip 0.1.7   Esc later",
    ] {
        assert!(text.contains(want), "missing {want:?}:\n{text}");
    }
    assert!(!app.handle_paste("ignored"));
    assert!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })
        .is_none()
    );
    assert!(app.handle_key(key(KeyCode::Char('2'))).is_none());
    assert_eq!(app.active_view, TuiView::Transfers);

    // Enter installs the offered tag; the spinner keeps the screen ticking.
    assert!(matches!(
        app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::InstallUpdate { version }) if version == "0.1.7"
    ));
    assert!(app.is_animating());
    let mut idle = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    );
    idle.update = app.update.clone();
    idle.active_view = TuiView::History;
    assert!(
        idle.is_animating(),
        "the install spinner needs a redraw every tick"
    );
    idle.update = None;
    assert!(!idle.is_animating());
    assert!(
        screen(&mut app, (80, 24))
            .join("\n")
            .contains("Downloading and verifying tdln 0.1.7…")
    );
    // A second Enter does not start a second install.
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    assert!(!app.show_update);
    assert!(screen(&mut app, (80, 24))[22].contains("Installing tdln 0.1.7…"));

    // A fresh offer while installing changes nothing.
    app.apply_worker_update(WorkerUpdate::UpdateAvailable(UpdateOffer {
        latest: "0.1.8".to_string(),
        ..update_offer(None)
    }));
    assert_eq!(
        app.update.as_ref().map(|u| &u.phase),
        Some(&UpdatePhase::Installing)
    );

    app.apply_worker_update(WorkerUpdate::UpdateInstalled {
        version: "0.1.7".to_string(),
    });
    assert_eq!(
        app.update.as_ref().map(|u| &u.phase),
        Some(&UpdatePhase::Installed)
    );
    let lines = screen(&mut app, (80, 24));
    assert!(lines[22].starts_with("✓ tdln 0.1.7 installed · restart tdln to use it"));
    app.handle_key(key(KeyCode::Char('u')));
    let text = screen(&mut app, (80, 24)).join("\n");
    assert!(text.contains("Installed tdln 0.1.7"), "{text}");
    assert!(text.contains("Restart tdln to use it. This session runs 0.1.6"));
    assert!(matches!(
        app.handle_key(key(KeyCode::Char('q'))),
        Some(UiCommand::Quit)
    ));
}

/// A copy a package manager owns gets its command, on one line where the terminal allows;
/// `s` drops the offer for good.
#[test]
fn managed_copies_see_their_command_and_can_skip_the_release() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
    app.apply_worker_update(WorkerUpdate::UpdateAvailable(update_offer(Some(
        CARGO_UPDATE,
    ))));
    app.handle_key(key(KeyCode::Char('u')));
    let wide = screen(&mut app, (120, 32)).join("\n");
    assert!(
        wide.contains("cargo install") && wide.contains(CARGO_UPDATE),
        "{wide}"
    );
    assert!(wide.contains("s skip 0.1.7   Esc close"));
    assert!(!wide.contains("Enter update now"));
    let narrow = screen(&mut app, (80, 24)).join("\n");
    // Too wide for 80 columns: it breaks between words, never inside one.
    for piece in [
        "cargo install --locked --git",
        "https://github.com/beautifulrem/tdl-next.git",
        "--tag v0.1.7",
        "tdl-cli",
    ] {
        assert!(narrow.contains(piece), "{piece:?}:\n{narrow}");
    }

    // Enter only closes: tdln does not replace a binary a package manager owns.
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    assert!(!app.show_update);
    app.handle_key(key(KeyCode::Char('u')));
    assert!(matches!(
        app.handle_key(key(KeyCode::Char('s'))),
        Some(UiCommand::SkipUpdate { version }) if version == "0.1.7"
    ));
    assert!(app.update.is_none() && !app.show_update);
    let lines = screen(&mut app, (80, 24));
    assert!(
        lines[23].contains("Not offering tdln 0.1.7 again"),
        "{lines:#?}"
    );
    assert!(!lines.join("\n").contains("is available"));
}

/// `U` puts the banner away for the session, giving its row back to the view; a failed
/// install comes back with the reason and a retry.
#[test]
fn update_banner_dismisses_and_a_failed_install_can_be_retried() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
    let before = screen(&mut app, (80, 24));
    app.apply_worker_update(WorkerUpdate::UpdateAvailable(update_offer(None)));
    assert_ne!(screen(&mut app, (80, 24)), before);
    assert!(app.handle_key(key(KeyCode::Char('U'))).is_none());
    assert_eq!(screen(&mut app, (80, 24)), before);
    // The same offer again (a later check) does not bring a dismissed banner back.
    app.apply_worker_update(WorkerUpdate::UpdateAvailable(update_offer(None)));
    assert_eq!(screen(&mut app, (80, 24)), before);

    app.handle_key(key(KeyCode::Char('u')));
    app.handle_key(key(KeyCode::Enter));
    app.apply_worker_update(WorkerUpdate::UpdateFailed {
        version: "0.1.7".to_string(),
        message: "checksum mismatch\nfor tdln.tar.gz".to_string(),
    });
    let text = screen(&mut app, (80, 24)).join("\n");
    assert!(text.contains("✗ Couldn't install tdln 0.1.7"), "{text}");
    assert!(text.contains("checksum mismatch for tdln.tar.gz"));
    assert!(text.contains("Enter retry   s skip 0.1.7   Esc close"));
    assert!(matches!(
        app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::InstallUpdate { version }) if version == "0.1.7"
    ));
}

/// Small terminals keep their layout: no banner row below 14 rows, yet `u` still opens a
/// dialog that fits.
#[test]
fn update_notice_fits_small_terminals() {
    for size in [(40, 12), (24, 8), (29, 14)] {
        let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
        let before = screen(&mut app, size);
        app.apply_worker_update(WorkerUpdate::UpdateAvailable(update_offer(Some(
            CARGO_UPDATE,
        ))));
        assert_eq!(screen(&mut app, size), before, "{size:?}");
        app.handle_key(key(KeyCode::Char('u')));
        let lines = screen(&mut app, size);
        let text = lines.join("\n");
        assert!(
            text.contains("Update tdln") || size.0 < 30,
            "{size:?}:\n{text}"
        );
        for line in &lines {
            assert!(
                display_width(line) <= usize::from(size.0),
                "{size:?}: {line:?}"
            );
        }
    }
}

#[test]
fn accounts_settings_panel_preserves_title_foreground_over_joined_border() {
    use ratatui::style::Color;

    for theme in [
        TuiTheme::from_mode(TuiColorMode::Color),
        TuiTheme::from_mode(TuiColorMode::Color).with_truecolor(true),
    ] {
        let mut app = seed_rich_app(theme);
        app.set_view(TuiView::Accounts);
        let buf = draw(&mut app, (80, 24));
        let mut found = false;
        for y in 0..buf.area.height {
            let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
            if let Some(byte_idx) = row.find("Settings") {
                let start_x = row[..byte_idx].chars().count() as u16;
                for offset in 0.."Settings".len() as u16 {
                    let cell = &buf[(start_x + offset, y)];
                    assert_eq!(
                        cell.fg,
                        Color::Reset,
                        "Settings title cell {:?} at ({}, {}) was clobbered by joined border",
                        cell.symbol(),
                        start_x + offset,
                        y
                    );
                }
                found = true;
                break;
            }
        }
        assert!(found, "expected Settings panel title in Accounts view");
    }
}

#[test]
fn help_overlay_renders_full_account_labels_without_clipping() {
    for size in [(80, 24), (50, 30)] {
        let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Mono));
        app.handle_key(key(KeyCode::Char('?')));
        let text = screen(&mut app, size).join("\n");
        assert!(
            text.contains("import Telegram Desktop (any view)"),
            "{size:?}:\n{text}"
        );
        assert!(
            text.contains("sign in / with QR (any view)"),
            "{size:?}:\n{text}"
        );
        assert!(text.contains("filter this view"), "{size:?}:\n{text}");
    }
}
