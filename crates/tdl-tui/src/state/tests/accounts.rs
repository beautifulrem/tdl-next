use super::*;

#[test]
fn auth_failed_clears_modal_input_and_sets_single_banner() {
    let mut app = mono_app();
    let token = tdl_protocol::CodeToken {
        phone: "+1000".to_string(),
        phone_code_hash: "h".to_string(),
    };
    app.auth.modal = Some(AuthModal::PhoneInput {
        phone: "+1000".to_string(),
    });
    let req_id = app.begin_auth_req();
    app.apply_worker_update(WorkerUpdate::AuthCodeSent {
        namespace: Namespace::default(),
        req_id,
        token,
    });
    match &mut app.auth.modal {
        Some(AuthModal::CodeInput { code, .. }) => {
            code.push_str("99999");
        }
        other => panic!("expected CodeInput modal, got {other:?}"),
    }
    let code_req = app.begin_auth_req();
    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: Namespace::default(),
        req_id: code_req,
        message: "Login failed: invalid login code".to_string(),
    });
    match &app.auth.modal {
        Some(AuthModal::CodeInput { code, .. }) => {
            assert!(code.is_empty(), "wrong code must be cleared for retype");
        }
        other => panic!("modal must stay open at CodeInput, got {other:?}"),
    }
    assert_eq!(
        app.auth.error.as_deref(),
        Some("Login failed: invalid login code")
    );
    assert!(!app.status.as_ref().is_some_and(|s| s.is_error));

    // TdataImport passcode is also cleared on AuthFailed.
    app.auth.modal = Some(AuthModal::TdataImport {
        path: "/tmp/tdata".to_string(),
        passcode: Redacted::new("wrong-pass".to_string()),
        editing_passcode: true,
        inspection: None,
        selected_account: 0,
    });
    let tdata_req = app.begin_auth_req();
    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: Namespace::default(),
        req_id: tdata_req,
        message: "tdata import failed: wrong passcode".to_string(),
    });
    match &app.auth.modal {
        Some(AuthModal::TdataImport { passcode, .. }) => {
            assert!(passcode.is_empty(), "wrong tdata passcode must be cleared");
        }
        other => panic!("expected TdataImport modal, got {other:?}"),
    }

    // Mismatched modal state must still settle auth_req so input is not stuck.
    let mismatched_req = app.begin_auth_req();
    app.apply_worker_update(WorkerUpdate::AuthCodeSent {
        namespace: Namespace::default(),
        req_id: mismatched_req,
        token: tdl_protocol::CodeToken {
            phone: "+1000".to_string(),
            phone_code_hash: "h".to_string(),
        },
    });
    assert!(!app.auth_pending());
}

#[test]
fn tdata_inspection_is_invalidated_on_edit_paste_and_auth_failure() {
    let mut app = mono_app();
    let sample_inspection = || tdl_engine::TdataInspection {
        tdata_dir: std::path::PathBuf::from("/tmp/tdata"),
        accounts: vec![tdl_engine::TdataAccountSummary {
            index: 0,
            user_id: 42,
            main_dc: 2,
            file_key: "key".into(),
        }],
    };

    app.auth.modal = Some(AuthModal::TdataImport {
        path: "/tmp/tdata".into(),
        passcode: Redacted::new(String::new()),
        editing_passcode: false,
        inspection: Some(sample_inspection()),
        selected_account: 1,
    });
    assert!(app.handle_paste("/sub"));
    let Some(AuthModal::TdataImport {
        inspection,
        selected_account,
        ..
    }) = &app.auth.modal
    else {
        panic!("expected TdataImport modal");
    };
    assert!(inspection.is_none(), "paste must clear stale inspection");
    assert_eq!(*selected_account, 0);

    // Re-populate and verify AuthFailed also clears inspection and zeroizes passcode.
    let req_id = app.begin_auth_req();
    app.auth.modal = Some(AuthModal::TdataImport {
        path: "/tmp/tdata".into(),
        passcode: Redacted::new("secret".into()),
        editing_passcode: true,
        inspection: Some(sample_inspection()),
        selected_account: 1,
    });
    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: Namespace::default(),
        req_id,
        message: "wrong passcode".into(),
    });
    let Some(AuthModal::TdataImport {
        passcode,
        inspection,
        selected_account,
        ..
    }) = &app.auth.modal
    else {
        panic!("expected TdataImport modal");
    };
    assert!(passcode.is_empty());
    assert!(inspection.is_none());
    assert_eq!(*selected_account, 0);
}

#[test]
fn a_failed_earlier_switch_does_not_revert_a_later_one() {
    let mut app = mono_app();
    let first = app.active_namespace.clone();
    let b = Namespace::new("b").expect("namespace");
    let c = Namespace::new("c").expect("namespace");
    app.switch_namespace(b.clone());
    app.switch_namespace(c.clone());

    // The worker stays on the first account after building `b` fails, then moves to `c`.
    app.apply_worker_update(WorkerUpdate::NamespaceSwitchFailed {
        requested: b.clone(),
        active_namespace: first,
        message: "Failed to switch engine to 'b': unreachable".to_string(),
    });
    assert_eq!(
        app.active_namespace, c,
        "a stale failure must not undo the switch to c"
    );
    app.apply_worker_update(WorkerUpdate::HistoryLoaded {
        namespace: c.clone(),
        history: Vec::new(),
    });
    assert!(
        app.accounts.switching_from.is_none(),
        "c's own data confirms the switch"
    );

    // A failure for the account the UI is waiting on still falls back.
    app.switch_namespace(b.clone());
    app.apply_worker_update(WorkerUpdate::NamespaceSwitchFailed {
        requested: b,
        active_namespace: c.clone(),
        message: "Failed to switch engine to 'b': unreachable".to_string(),
    });
    assert_eq!(app.active_namespace, c);
    assert!(app.status.as_ref().is_some_and(|s| s.is_error));
}

#[test]
fn the_engine_being_replaced_cannot_reach_the_new_account() {
    let mut app = mono_app();
    app.switch_namespace(Namespace::new("b").expect("namespace"));
    let banner = app.status.clone();
    app.apply_engine_event(EngineEvent::LogNotice {
        level: tdl_engine::NoticeLevel::Info,
        task_id: None,
        message: "notice from the previous account".to_string(),
    });
    app.apply_engine_event(EngineEvent::Error {
        task_id: None,
        message: "error from the previous account".to_string(),
        retryable: false,
    });
    app.apply_engine_event(EngineEvent::TaskStateChanged {
        task_id: TransferId::new(),
        from: Some(TransferState::Running),
        to: TransferState::Completed,
        reason: None,
        at_ms: 1,
    });
    assert_eq!(app.status, banner);
    assert!(
        !app.transfers.fx_completed,
        "another account's finished task must not set off fireworks"
    );
}

/// One update of each namespaced kind, tagged with `ns`. `AuthPasswordRequired` is left
/// out: its 2FA challenge can only be built by the engine.
fn namespaced_updates(ns: &Namespace) -> Vec<WorkerUpdate> {
    let namespace = || ns.clone();
    vec![
        WorkerUpdate::TasksLoaded {
            namespace: namespace(),
            tasks: vec![TransferTask::new(
                ns.clone(),
                TransferKind::Download,
                10,
                1_700_000_000,
            )],
        },
        WorkerUpdate::HistoryLoaded {
            namespace: namespace(),
            history: Vec::new(),
        },
        WorkerUpdate::DialogsLoaded {
            namespace: namespace(),
            dialogs: Vec::new(),
            error: Some("dialogs down".to_string()),
        },
        WorkerUpdate::ChatMediaLoaded {
            before: 0,
            namespace: namespace(),
            peer: user_peer_or_chan(false),
            topics: Vec::new(),
            messages: Vec::new(),
            error: None,
        },
        WorkerUpdate::NetworkMetricsLoaded {
            namespace: namespace(),
            pool: DcPoolTelemetry::default(),
            ntp_offset_ms: Some(5),
        },
        WorkerUpdate::NetworkDiagnosticsLoaded {
            namespace: namespace(),
            pool: DcPoolTelemetry::default(),
            ntp_offset_ms: Some(5),
            doctor: None,
            error: Some("probe failed".to_string()),
        },
        WorkerUpdate::AuthFailed {
            namespace: namespace(),
            req_id: 1,
            message: "bad code".to_string(),
        },
        WorkerUpdate::AuthCodeSent {
            namespace: namespace(),
            req_id: 1,
            token: tdl_protocol::CodeToken {
                phone: "+1000".to_string(),
                phone_code_hash: "h".to_string(),
            },
        },
        WorkerUpdate::AuthQrStep {
            namespace: namespace(),
            req_id: 1,
            step: QrStepOutcome::Token {
                login_url: zeroize::Zeroizing::new("tg://login?token=AQ".to_string()),
                expires_unix: 1,
            },
        },
        WorkerUpdate::NamespaceSwitchFailed {
            requested: namespace(),
            active_namespace: Namespace::new("fallback").expect("namespace"),
            message: "switch failed".to_string(),
        },
    ]
}

/// An app mid-switch with a phone dialog waiting, so every namespaced update that is
/// applied leaves a visible trace.
fn app_awaiting_switch_and_code() -> TuiApp {
    let mut app = mono_app();
    app.accounts.switching_from = Some(Namespace::new("previous").expect("namespace"));
    app.auth.modal = Some(AuthModal::PhoneInput {
        phone: "+1000".to_string(),
    });
    let _ = app.begin_auth_req();
    app
}

#[test]
fn updates_for_another_account_change_nothing() {
    let other = Namespace::new("other").expect("namespace");
    let mut stale = namespaced_updates(&other);
    stale.push(WorkerUpdate::EngineEvent(Box::new(
        EngineEvent::TaskAdded {
            task_id: TransferId::new(),
            namespace: other,
            kind: TransferKind::Download,
            total_bytes: 10,
            destination: None,
        },
    )));
    for upd in stale {
        let mut app = app_awaiting_switch_and_code();
        let before = format!("{app:?}");
        let label = format!("{upd:?}");
        app.apply_worker_update(upd);
        assert_eq!(format!("{app:?}"), before, "{label}");
    }
}

#[test]
fn updates_for_the_active_account_confirm_a_pending_switch() {
    for upd in namespaced_updates(&Namespace::default()) {
        let mut app = app_awaiting_switch_and_code();
        let label = format!("{upd:?}");
        app.apply_worker_update(upd);
        assert!(app.accounts.switching_from.is_none(), "{label}");
    }
}

#[test]
fn tdata_inspect_and_qr_progress_clear_stale_auth_error_banner() {
    let ns = Namespace::default();

    // TdataInspected clears a stale error from a previous failed inspect/import attempt.
    let mut app = mono_app();
    app.auth.modal = Some(AuthModal::TdataImport {
        path: "/tmp/tdata".to_string(),
        passcode: Redacted::new(String::new()),
        editing_passcode: false,
        inspection: None,
        selected_account: 0,
    });
    let req1 = app.begin_auth_req();
    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: ns.clone(),
        req_id: req1,
        message: "tdata inspect failed: wrong passcode".to_string(),
    });
    assert!(app.auth.error.is_some());
    assert!(app.status.is_none());
    let req2 = app.begin_auth_req();
    app.apply_worker_update(WorkerUpdate::TdataInspected {
        namespace: ns.clone(),
        req_id: req2,
        inspection: tdl_engine::TdataInspection {
            tdata_dir: std::path::PathBuf::from("/tmp/tdata"),
            accounts: Vec::new(),
        },
    });
    assert!(app.auth.error.is_none());
    assert!(app.status.is_none());

    // QrStepOutcome::Token clears a stale error from a prior QR poll failure.
    app.auth.modal = Some(AuthModal::QrLogin {
        login_url: Redacted::new(String::new()),
        expires_unix: 0,
        status: "Starting".to_string(),
    });
    let qr1 = app.begin_auth_req();
    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: ns.clone(),
        req_id: qr1,
        message: "QR poll failed: transient".to_string(),
    });
    assert!(app.auth.error.is_some());
    assert!(app.status.is_none());
    let qr2 = app.begin_auth_req();
    app.apply_worker_update(WorkerUpdate::AuthQrStep {
        namespace: ns,
        req_id: qr2,
        step: QrStepOutcome::Token {
            login_url: zeroize::Zeroizing::new("tg://login?token=AQ".to_string()),
            expires_unix: 123,
        },
    });
    assert!(app.auth.error.is_none());
    assert!(app.status.is_none());
}

#[test]
fn logout_failed_and_tdata_imported_clear_quiesced_loading_flags() {
    let ns = Namespace::default();
    let mut app = mono_app();
    app.chats.dialogs_loading = true;
    app.chats.dialogs.push(ChatEntry {
        dialog: tdl_protocol::DialogSummary {
            peer: tdl_protocol::PeerRefData {
                kind: tdl_protocol::PeerIdKind::Channel,
                id: 7,
                access_hash: None,
            },
            title: "Channel".to_string(),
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
        loading_before: Some(0),
        error: None,
    });

    app.apply_worker_update(WorkerUpdate::LogoutFailed {
        namespace: ns.clone(),
        message: "Logout failed: not found".to_string(),
    });
    assert!(!app.chats.dialogs_loading);
    assert!(app.chats.dialogs[0].loading_before.is_none());
    assert!(app.status.as_ref().is_some_and(|s| s.is_error));

    // Re-mark chat loading, then deliver TdataImported and verify loading is cleared.
    app.chats.dialogs[0].loading_before = Some(0);
    app.auth.pending = Some(1);
    app.apply_worker_update(WorkerUpdate::TdataImported {
        req_id: 1,
        outcome: tdl_engine::TdataImportOutcome {
            tdata_dir: std::path::PathBuf::from("/tmp/tdata"),
            account_index: 0,
            file_key: "key".to_string(),
            desktop_logged_out: false,
            session: tdl_engine::AuthSessionInfo {
                namespace: ns,
                user_id: 1,
                username: None,
                first_name: None,
                last_name: None,
                is_bot: false,
                home_dc: 2,
            },
        },
    });
    assert!(app.chats.dialogs[0].loading_before.is_none());
}

#[test]
fn logged_out_status_banner_uses_plain_language_summary() {
    let ns = Namespace::new("work").expect("ns");
    let mut app = mono_app();
    app.active_namespace = ns.clone();

    app.apply_worker_update(WorkerUpdate::LoggedOut(tdl_engine::LogoutSummary {
        namespace: ns,
        remote_logged_out: true,
        local_purged: true,
    }));

    let banner = app.status.as_ref().expect("status banner");
    assert!(!banner.is_error);
    assert_eq!(
        banner.message,
        "Logged out of namespace 'work' (Telegram session ended, local data removed)"
    );
    assert!(!banner.message.contains("remote="));
    assert!(!banner.message.contains("local_purged="));
}

#[test]
fn command_not_sent_routes_active_modal_queue_busy_to_auth_error_and_disconnect_to_status() {
    let mut app = mono_app();
    app.auth.modal = Some(AuthModal::PhoneInput {
        phone: "+15550100".to_string(),
    });
    let req_id = app.begin_auth_req();
    app.command_not_sent(
        UiCommand::LoginCodeStart {
            req_id,
            phone: "+15550100".to_string(),
        },
        false,
    );
    assert!(!app.auth_pending());
    assert!(
        app.auth
            .error
            .as_deref()
            .is_some_and(|e| e.contains("Worker queue busy"))
    );
    assert!(
        app.status.is_none(),
        "queue-busy modal auth error must not hijack global status"
    );

    let req2 = app.begin_auth_req();
    app.command_not_sent(
        UiCommand::LoginCodeStart {
            req_id: req2,
            phone: "+15550100".to_string(),
        },
        true,
    );
    assert!(!app.auth_pending());
    assert!(
        app.status
            .as_ref()
            .is_some_and(|s| s.is_error && s.message.contains("Worker disconnected")),
        "worker disconnect must stay on global status"
    );
}
