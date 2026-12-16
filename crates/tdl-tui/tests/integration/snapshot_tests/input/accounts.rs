use super::*;

#[test]
fn active_account_keeps_focus_and_auth_modal_takes_priority_over_help() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    // Accounts: Enter on already-active namespace does not emit SwitchNamespace.
    app.handle_key(key(KeyCode::Char('6')));
    assert_eq!(app.accounts.selected, 0);
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());

    // AuthModal renders above Help overlay even if both flags are set, and accepts Paste.
    app.show_help = true;
    app.auth.modal = Some(tdl_tui::AuthModal::PhoneInput {
        phone: String::new(),
    });
    assert!(app.handle_paste("+1555\n0199"));
    let frame_txt = screen(&mut app, (100, 28)).join("\n");
    assert!(frame_txt.contains("Sign in"));
    assert!(frame_txt.contains("+1555 0199"));
    app.show_help = false;
    app.handle_key(key(KeyCode::Esc));
}

#[test]
fn desktop_passcode_accepts_question_mark_and_narrow_filter_stays_visible() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    app.handle_key(key(KeyCode::Char('6')));
    // TdataImport allows typing '?' in passcode; F2 triggers InspectTdata.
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

    // Ultra-narrow (<30 cols) terminal still displays active filter bar.
    app.handle_key(key(KeyCode::Char('/')));
    app.handle_key(key(KeyCode::Char('w')));
    assert!(screen(&mut app, (24, 10)).join("\n").contains("/ w▏"));
}

#[test]
fn switching_accounts_clears_errors_and_telemetry() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    // Accounts renders accounts_error visibly, and switch_namespace purges rate_limits & pool_telemetry.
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
    assert!(
        screen(&mut app, (100, 28))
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
fn long_desktop_path_and_filter_keep_the_cursor_visible() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    // Long TdataImport path and narrow filter keep trailing text & cursor '_' visible.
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
    let tdata_frame = screen(&mut app, (80, 24)).join("\n");
    assert!(tdata_frame.contains("Import Telegram Desktop"));
    assert!(
        tdata_frame.contains("final_tdata_dir▏"),
        "long input must scroll left so tail & cursor stay visible:\n{tdata_frame}"
    );
    app.handle_key(key(KeyCode::Esc));

    // Narrow filter tail keeps cursor & end of query visible.
    app.handle_key(key(KeyCode::Char('/')));
    assert!(app.handle_paste("abcdefghijklmnopqrstuvwxyz_end"));
    let narrow_frame = screen(&mut app, (24, 10)).join("\n");
    assert!(
        narrow_frame.contains("_end▏"),
        "narrow filter must keep trailing chars and cursor visible:\n{narrow_frame}"
    );
    app.handle_key(key(KeyCode::Esc));
}

#[test]
fn qr_failure_can_be_retried_and_the_login_url_wraps() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    app.handle_key(key(KeyCode::Char('6')));
    // QR Login: failed start updates status & surfaces error inside modal even on short terminal (height < 14),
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
    let short_qr = screen(&mut app, (60, 11)).join("\n");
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
    let qr_frame = screen(&mut app, (50, 16)).join("\n");
    assert!(
        qr_frame.contains("tg://login?token=") && qr_frame.contains("ghijk"),
        "QR URL must wrap intact without truncating token suffix:\n{qr_frame}"
    );
    assert!(matches!(
        app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::LoginQrStep { .. })
    ));
    app.handle_key(key(KeyCode::Esc));
}

#[test]
fn empty_phone_cannot_submit_and_backtab_selects_passcode() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    clear_active_profile(&mut app);
    app.handle_key(key(KeyCode::Char('6')));
    // PhoneInput ignores Enter when empty and TdataImport supports Shift+Tab (BackTab).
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
}

#[test]
fn namespace_switch_ignores_unscoped_updates_until_the_new_account_confirms() {
    let mut app = seed_rich_app(TuiTheme::from_mode(TuiColorMode::Color));
    // Namespace switch drops stale un-namespaced pool/rate-limit updates until new namespace confirms.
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
