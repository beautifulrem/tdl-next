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
            loading_before: None,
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
            loading_before: None,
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

mod golden;
mod input;
mod media;
mod update;
