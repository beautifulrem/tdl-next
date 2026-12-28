use super::*;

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
    "mono/Transfers=879be06570b1805e",
    "mono/Queue=35ce07898e1adc1e",
    "mono/History=1e1742301daa1c1f",
    "mono/Chats=60a31c3b847207e6",
    "mono/Network=630fa54b1fb13e38",
    "mono/Accounts=983c3153e33660bc",
    "mono/overlays=0de463696a20a0ca",
    "mono/update=7a64d3e0d8e4c998",
    "mono/splash=10e4513f4fde28f3",
    "mono/plasma=1e9704fc69805698",
    "mono/transition-toast-fireworks=db5bcb946e40b7b7",
    "color/Transfers=3a9c6f3b423e14c4",
    "color/Queue=965ba8dbd3fa6f78",
    "color/History=490f66ed20ca107b",
    "color/Chats=ca1158830350c0aa",
    "color/Network=446866ad5b0c7fa2",
    "color/Accounts=46745928f23e109c",
    "color/overlays=d03cf654921e3358",
    "color/update=4ceb8d58b8dc5a4a",
    "color/splash=4f3518d331347201",
    "color/plasma=f4a7832ea7050970",
    "color/transition-toast-fireworks=cb73b45721646a14",
    "truecolor/Transfers=6bd428d88592e563",
    "truecolor/Queue=93b8557e07cd81e7",
    "truecolor/History=7222a8a544f42ddd",
    "truecolor/Chats=f65927182e23703c",
    "truecolor/Network=7e993112978140b3",
    "truecolor/Accounts=1f0b29e3a3f945ca",
    "truecolor/overlays=059980e9096e1fc1",
    "truecolor/update=f5d4ed03accdf013",
    "truecolor/splash=f0113e3f40674345",
    "truecolor/plasma=1e8ae5775817d37c",
    "truecolor/transition-toast-fireworks=7aba01eaeeaab8c8",
];

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

fn view_hash(theme: &TuiTheme, view: TuiView) -> u64 {
    let mut hash = FNV_OFFSET;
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
    hash
}

fn overlays_hash(theme: &TuiTheme) -> u64 {
    let mut hash = FNV_OFFSET;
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
            next_sign_in: None,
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
    hash
}

fn update_hash(theme: &TuiTheme) -> u64 {
    let mut hash = FNV_OFFSET;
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
    hash
}

fn splash_hash(theme: &TuiTheme) -> u64 {
    let mut hash = FNV_OFFSET;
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
    hash
}

fn plasma_hash(theme: &TuiTheme) -> u64 {
    let mut hash = FNV_OFFSET;
    let mut app = TuiApp::new(TuiConfig::default(), theme.clone());
    app.enable_effects();
    draw_into(&mut hash, &mut app, (100, 30));
    for step in [250, 700, 1_300] {
        app.advance_effects(std::time::Duration::from_millis(step));
        draw_into(&mut hash, &mut app, (100, 30));
        draw_into(&mut hash, &mut app, (50, 16));
    }
    hash
}

fn transition_hash(theme: &TuiTheme) -> u64 {
    let mut hash = FNV_OFFSET;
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
    assert_eq!(
        app.transfers.live_snapshots[&fixed_id(1)].state,
        TransferState::Completed
    );
    app.on_tick();
    for step in [0, 300, 500, 600] {
        app.advance_effects(std::time::Duration::from_millis(step));
        draw_into(&mut hash, &mut app, (100, 30));
    }
    hash
}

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
            let hash = view_hash(theme, view);
            actual.push(format!("{mode}/{view:?}={hash:016x}"));
        }
        for (name, hash) in [
            ("overlays", overlays_hash(theme)),
            ("update", update_hash(theme)),
            ("splash", splash_hash(theme)),
            ("plasma", plasma_hash(theme)),
            ("transition-toast-fireworks", transition_hash(theme)),
        ] {
            actual.push(format!("{mode}/{name}={hash:016x}"));
        }
    }
    assert_eq!(actual, GOLDEN, "actual:\n{actual:#?}");
}
