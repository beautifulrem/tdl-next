use super::*;

#[test]
fn login_step_ignores_input_until_the_worker_answers() {
    let mut app = mono_app();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    app.auth.modal = Some(AuthModal::PhoneInput {
        phone: "+15550100".to_string(),
    });
    let Some(UiCommand::LoginCodeStart { req_id, .. }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected LoginCodeStart");
    };
    assert!(
        app.handle_key(key(KeyCode::Enter)).is_none(),
        "Enter resent the step"
    );
    app.handle_key(key(KeyCode::Char('9')));
    assert!(!app.handle_paste("123"));
    assert!(matches!(
        &app.auth.modal,
        Some(AuthModal::PhoneInput { phone }) if phone == "+15550100"
    ));

    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: Namespace::default(),
        req_id,
        message: "Login code start failed: flood".to_string(),
    });
    assert!(matches!(
        app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::LoginCodeStart { .. })
    ));
}

#[test]
fn desktop_import_keeps_the_inspected_directory_and_account() {
    let mut app = mono_app();
    let inspection = TdataInspection {
        tdata_dir: PathBuf::from("resolved/tdata"),
        accounts: vec![TdataAccountSummary {
            index: 3,
            user_id: 1003,
            main_dc: 4,
            file_key: "key3".into(),
        }],
    };
    app.auth.modal = Some(AuthModal::TdataImport {
        path: String::new(),
        passcode: Redacted::new(String::new()),
        editing_passcode: false,
        inspection: Some(inspection.clone()),
        selected_account: 0,
    });
    let cmd = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(cmd, Some(UiCommand::ImportTdata {
            account_index: Some(3), inspection: Some(view), ..
        }) if view == inspection));
}

#[test]
fn tdata_import_modal_allows_typing_j_and_k_after_inspection() {
    let mut app = mono_app();
    app.auth.modal = Some(AuthModal::TdataImport {
        path: String::new(),
        passcode: Redacted::new(String::new()),
        editing_passcode: false,
        inspection: Some(TdataInspection {
            tdata_dir: PathBuf::from("/tmp/tdata"),
            accounts: vec![
                TdataAccountSummary {
                    index: 0,
                    user_id: 1001,
                    main_dc: 1,
                    file_key: "key0".to_string(),
                },
                TdataAccountSummary {
                    index: 1,
                    user_id: 1002,
                    main_dc: 2,
                    file_key: "key1".to_string(),
                },
            ],
        }),
        selected_account: 0,
    });

    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));

    match app.auth.modal.as_ref().expect("modal") {
        AuthModal::TdataImport {
            path,
            passcode,
            selected_account,
            ..
        } => {
            assert_eq!(path, "jk");
            assert_eq!(passcode.as_str(), "j");
            assert_eq!(*selected_account, 0);
        }
        other => panic!("unexpected modal: {other:?}"),
    }
}

#[test]
fn auth_modal_and_ui_command_debug_redact_secrets() {
    let modal = AuthModal::TdataImport {
        path: "/tmp/tdata".to_string(),
        passcode: Redacted::new("super-secret-passcode".to_string()),
        editing_passcode: true,
        inspection: None,
        selected_account: 0,
    };
    let modal_dbg = format!("{modal:?}");
    assert!(!modal_dbg.contains("super-secret-passcode"));
    assert!(modal_dbg.contains("[REDACTED]"));

    let qr_modal = AuthModal::QrLogin {
        login_url: Redacted::new("tg://login?token=SECRET_QR_TOKEN".to_string()),
        expires_unix: 1_800_000_000,
        status: "waiting".to_string(),
    };
    let qr_dbg = format!("{qr_modal:?}");
    assert!(!qr_dbg.contains("SECRET_QR_TOKEN"));
    assert!(qr_dbg.contains("[REDACTED]"));

    let cmd = UiCommand::ImportTdata {
        req_id: 1,
        path: Some(PathBuf::from("/tmp/tdata")),
        passcode: Redacted::new("super-secret-passcode".to_string()),
        account_index: Some(0),
        inspection: None,
    };
    let cmd_dbg = format!("{cmd:?}");
    assert!(!cmd_dbg.contains("super-secret-passcode"));
    assert!(cmd_dbg.contains("[REDACTED]"));
}

#[test]
fn sign_in_steps_answered_after_esc_do_not_reopen_the_dialog() {
    let mut app = mono_app();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

    let Some(UiCommand::LoginQrStart { req_id: qr_req }) = app.handle_key(key(KeyCode::Char('Q')))
    else {
        panic!("expected LoginQrStart");
    };
    app.handle_key(key(KeyCode::Esc));
    app.apply_worker_update(WorkerUpdate::AuthQrStep {
        namespace: Namespace::default(),
        req_id: qr_req,
        step: tdl_engine::QrStepOutcome::Token {
            login_url: zeroize::Zeroizing::new("tg://login?token=AQID".to_string()),
            expires_unix: 1_800_000_000,
        },
    });
    assert!(
        app.auth.modal.is_none(),
        "a late QR token reopened the dialog"
    );

    app.handle_key(key(KeyCode::Char('c')));
    assert!(app.handle_paste("+15550100"));
    let Some(UiCommand::LoginCodeStart {
        req_id: code_req, ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected LoginCodeStart");
    };
    app.handle_key(key(KeyCode::Esc));
    app.apply_worker_update(WorkerUpdate::AuthCodeSent {
        namespace: Namespace::default(),
        req_id: code_req,
        token: tdl_protocol::CodeToken {
            phone: "+15550100".to_string(),
            phone_code_hash: "h".to_string(),
        },
    });
    assert!(
        app.auth.modal.is_none(),
        "a late code step reopened the dialog"
    );

    // Starting over does not pick up the answer to the abandoned request either.
    app.handle_key(key(KeyCode::Char('c')));
    app.apply_worker_update(WorkerUpdate::AuthCodeSent {
        namespace: Namespace::default(),
        req_id: code_req,
        token: tdl_protocol::CodeToken {
            phone: "+15550100".to_string(),
            phone_code_hash: "h".to_string(),
        },
    });
    assert!(matches!(
        app.auth.modal,
        Some(AuthModal::PhoneInput { ref phone }) if phone.is_empty()
    ));
}

#[test]
fn a_step_sent_again_after_esc_gets_its_own_answer() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let token = |hash: &str| tdl_protocol::CodeToken {
        phone: "+15550100".to_string(),
        phone_code_hash: hash.to_string(),
    };
    for is_error in [false, true] {
        let mut app = mono_app();
        app.handle_key(key(KeyCode::Char('c')));
        assert!(app.handle_paste("+15550100"));
        let Some(UiCommand::LoginCodeStart {
            req_id: old_req, ..
        }) = app.handle_key(key(KeyCode::Enter))
        else {
            panic!("expected initial LoginCodeStart");
        };
        app.handle_key(key(KeyCode::Esc));

        // Reopening and submitting immediately gets a new req_id; stale answers are ignored.
        app.handle_key(key(KeyCode::Char('c')));
        assert!(app.handle_paste("+15550100"));
        let Some(UiCommand::LoginCodeStart {
            req_id: new_req, ..
        }) = app.handle_key(key(KeyCode::Enter))
        else {
            panic!("expected retry LoginCodeStart");
        };
        assert_ne!(old_req, new_req);
        assert!(app.auth_pending());

        let late = if is_error {
            WorkerUpdate::AuthFailed {
                namespace: Namespace::default(),
                req_id: old_req,
                message: "Login failed: answer to the abandoned step".to_string(),
            }
        } else {
            WorkerUpdate::AuthCodeSent {
                namespace: Namespace::default(),
                req_id: old_req,
                token: token("abandoned"),
            }
        };
        app.apply_worker_update(late);
        assert!(matches!(
            app.auth.modal,
            Some(AuthModal::PhoneInput { ref phone }) if phone == "+15550100"
        ));
        assert!(app.auth_pending());
        assert!(!app.status.as_ref().is_some_and(|s| s.is_error));
        assert!(app.auth.error.is_none());

        app.apply_worker_update(WorkerUpdate::AuthCodeSent {
            namespace: Namespace::default(),
            req_id: new_req,
            token: token("current"),
        });
        assert!(matches!(
            app.auth.modal,
            Some(AuthModal::CodeInput { ref token, .. }) if token.phone_code_hash == "current"
        ));
        assert!(!app.auth_pending());
    }
}

#[test]
fn typing_and_pasting_edit_the_open_dialogs_field() {
    let mut app = mono_app();
    let press = |app: &mut TuiApp, code| app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));

    app.auth.modal = Some(AuthModal::CodeInput {
        token: tdl_protocol::CodeToken {
            phone: "+1000".to_string(),
            phone_code_hash: "h".to_string(),
        },
        code: Redacted::new(String::new()),
    });
    press(&mut app, KeyCode::Char('1'));
    press(&mut app, KeyCode::Char('2'));
    press(&mut app, KeyCode::Backspace);
    assert!(app.handle_paste("34"));
    match press(&mut app, KeyCode::Enter) {
        Some(UiCommand::LoginCodeComplete { code, .. }) => assert_eq!(code.as_str(), "134"),
        other => panic!("expected the typed code, got {other:?}"),
    }
    app.auth.pending = None;

    app.auth.modal = Some(AuthModal::TdataImport {
        path: String::new(),
        passcode: Redacted::new(String::new()),
        editing_passcode: false,
        inspection: None,
        selected_account: 0,
    });
    press(&mut app, KeyCode::Char('a'));
    press(&mut app, KeyCode::Char('b'));
    press(&mut app, KeyCode::Backspace);
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Char('x'));
    assert!(app.handle_paste("yz"));
    press(&mut app, KeyCode::Backspace);
    match press(&mut app, KeyCode::Enter) {
        Some(UiCommand::ImportTdata { path, passcode, .. }) => {
            assert_eq!(path, Some(PathBuf::from("a")));
            assert_eq!(passcode.as_str(), "xy");
        }
        other => panic!("expected the typed path and passcode, got {other:?}"),
    }

    for modal in [
        AuthModal::QrLogin {
            login_url: Redacted::new("tg://login?token=AQ".to_string()),
            expires_unix: 1,
            status: "waiting".to_string(),
        },
        AuthModal::ConfirmLogout {
            namespace: Namespace::default(),
            revision: None,
            next_sign_in: None,
        },
    ] {
        app.auth.modal = Some(modal);
        assert!(!app.handle_paste("text"), "{:?}", app.auth.modal);
    }
}

#[test]
fn tdata_import_and_qr_login_gate_duplicate_submits_with_auth_pending() {
    let mut app = mono_app();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

    let Some(UiCommand::LoginQrStart { req_id: qr_req }) = app.handle_key(key(KeyCode::Char('Q')))
    else {
        panic!("expected LoginQrStart");
    };
    assert!(app.auth_pending());
    assert!(
        app.handle_key(key(KeyCode::Enter)).is_none(),
        "second Enter while LoginQrStart is in flight must be ignored"
    );
    app.apply_worker_update(WorkerUpdate::AuthQrStep {
        namespace: Namespace::default(),
        req_id: qr_req,
        step: tdl_engine::QrStepOutcome::Token {
            login_url: zeroize::Zeroizing::new("tg://login?token=AQ".to_string()),
            expires_unix: 1_800_000_000,
        },
    });
    assert!(!app.auth_pending());
    app.handle_key(key(KeyCode::Esc));

    app.handle_key(key(KeyCode::Char('i')));
    let Some(UiCommand::ImportTdata {
        req_id: tdata_req, ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected ImportTdata");
    };
    assert!(app.auth_pending());
    assert!(
        app.handle_key(key(KeyCode::Enter)).is_none(),
        "duplicate Enter while ImportTdata is in flight must be ignored"
    );
    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: Namespace::default(),
        req_id: tdata_req,
        message: "tdata import failed: wrong passcode".to_string(),
    });
    assert!(!app.auth_pending());
}

#[test]
fn qr_auth_failure_stops_auto_polling() {
    let mut app = mono_app();
    app.auth.modal = Some(AuthModal::QrLogin {
        login_url: Redacted::new("tg://login?token=failed".to_string()),
        expires_unix: i32::MAX,
        status: "Waiting for scan".to_string(),
    });
    app.auth.qr_poll_token = 9;
    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: Namespace::default(),
        req_id: 9,
        message: "QR poll failed".to_string(),
    });
    assert_eq!(app.auth.qr_poll_token, 0);
    assert!(app.auth.error.is_some());
    assert!(app.status.is_none());
}

#[test]
fn stale_auth_req_id_reply_does_not_affect_superseded_flow() {
    let mut app = mono_app();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let Some(UiCommand::LoginQrStart { req_id: stale_id }) =
        app.handle_key(key(KeyCode::Char('Q')))
    else {
        panic!("expected initial LoginQrStart");
    };
    assert!(app.auth_pending());
    app.handle_key(key(KeyCode::Esc));
    assert!(!app.auth_pending());

    // Start a brand-new QR attempt immediately without waiting for the old one.
    let Some(UiCommand::LoginQrStart { req_id: current_id }) =
        app.handle_key(key(KeyCode::Char('Q')))
    else {
        panic!("expected new LoginQrStart");
    };
    assert_ne!(current_id, stale_id);
    assert!(app.auth_pending());

    // Late failure from the superseded request is ignored.
    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: Namespace::default(),
        req_id: stale_id,
        message: "stale failure".to_string(),
    });
    assert!(app.auth_pending());
    assert!(app.auth.error.is_none());
    assert!(app.status.is_none());

    let stale_info = tdl_engine::AuthSessionInfo {
        namespace: Namespace::default(),
        user_id: 999,
        username: None,
        first_name: None,
        last_name: None,
        is_bot: false,
        home_dc: 2,
    };
    app.apply_worker_update(WorkerUpdate::AuthCompleted {
        req_id: stale_id,
        info: stale_info.clone(),
    });
    assert!(app.auth_pending());
    assert!(app.status.is_none());

    app.apply_worker_update(WorkerUpdate::AuthQrStep {
        namespace: Namespace::default(),
        req_id: stale_id,
        step: tdl_engine::QrStepOutcome::Success(stale_info.clone()),
    });
    assert!(app.auth_pending());
    assert!(app.status.is_none());

    app.apply_worker_update(WorkerUpdate::TdataImported {
        req_id: stale_id,
        outcome: tdl_engine::TdataImportOutcome {
            tdata_dir: std::path::PathBuf::from("/tmp/stale-tdata"),
            account_index: 0,
            file_key: "stale-key".to_string(),
            desktop_logged_out: false,
            session: stale_info,
        },
    });
    assert!(app.auth_pending());
    assert!(app.status.is_none());

    // Matching reply settles the active request.
    app.apply_worker_update(WorkerUpdate::AuthQrStep {
        namespace: Namespace::default(),
        req_id: current_id,
        step: tdl_engine::QrStepOutcome::Token {
            login_url: zeroize::Zeroizing::new("tg://login?token=fresh".to_string()),
            expires_unix: 1_800_000_000,
        },
    });
    assert!(!app.auth_pending());
    assert!(matches!(
        app.auth.modal.as_ref(),
        Some(AuthModal::QrLogin { login_url, .. }) if login_url.as_str() == "tg://login?token=fresh"
    ));
}

#[test]
fn sign_in_keys_wait_for_pending_namespace_switch_and_failed_switch_clears_modal() {
    let mut app = mono_app();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let target = Namespace::new("work").expect("valid namespace");
    let _ = app.switch_namespace(target.clone());
    assert!(app.accounts.switching_from.is_some());

    for ch in ['c', 'Q', 'i', 'L'] {
        let cmd = app.handle_key(key(KeyCode::Char(ch)));
        assert!(
            !matches!(
                cmd,
                Some(
                    UiCommand::LoginQrStart { .. }
                        | UiCommand::LoginCodeStart { .. }
                        | UiCommand::ImportTdata { .. }
                )
            ),
            "key '{ch}' must not emit auth command while switching: {cmd:?}"
        );
        assert!(app.auth.modal.is_none());
        assert!(
            app.status
                .as_ref()
                .is_some_and(|s| s.message.contains("Still switching"))
        );
    }

    // Defense-in-depth: a failed switch also clears any stale modal/request state.
    app.auth.modal = Some(AuthModal::PhoneInput {
        phone: "+1".to_string(),
    });
    app.auth.pending = Some(99);
    app.auth.qr_poll_token = 99;
    app.apply_worker_update(WorkerUpdate::NamespaceSwitchFailed {
        requested: target,
        active_namespace: Namespace::default(),
        message: "connect failed".to_string(),
    });
    assert_eq!(app.active_namespace, Namespace::default());
    assert!(app.auth.modal.is_none());
    assert!(!app.auth_pending());
    assert_eq!(app.auth.qr_poll_token, 0);
}

#[test]
fn paste_strips_trailing_newlines_without_corrupting_masked_passwords() {
    let mut app = mono_app();
    app.auth.modal = Some(AuthModal::TdataImport {
        path: "/tmp/tdata".to_string(),
        passcode: crate::state::Redacted::new(String::new()),
        editing_passcode: true,
        inspection: None,
        selected_account: 0,
    });

    assert!(!app.handle_paste("\r\n"));
    assert!(app.handle_paste("s3cret\r\n"));
    let Some(AuthModal::TdataImport { passcode, .. }) = &app.auth.modal else {
        panic!("expected TdataImport");
    };
    assert_eq!(passcode.as_str(), "s3cret");

    // Intentional trailing space is preserved when followed by newline.
    assert!(app.handle_paste(" \n"));
    let Some(AuthModal::TdataImport { passcode, .. }) = &app.auth.modal else {
        panic!("expected TdataImport");
    };
    assert_eq!(passcode.as_str(), "s3cret ");
}

#[test]
fn signed_in_chained_namespace_creation_opens_deferred_sign_in_modal() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

    for (shortcut, target_name) in [('c', "work"), ('Q', "qr_acct"), ('i', "desktop1")] {
        let mut app = mono_app();
        app.accounts.entries[0].authenticated = true;

        let _ = app.handle_key(key(KeyCode::Char(shortcut)));
        assert_eq!(app.active_view, TuiView::Accounts);
        assert!(matches!(
            app.auth.modal,
            Some(AuthModal::NewNamespace { .. })
        ));

        for ch in target_name.chars() {
            assert!(app.handle_key(key(KeyCode::Char(ch))).is_none());
        }
        let target_ns = Namespace::new(target_name).expect("valid namespace");
        let cmd = app.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(cmd, Some(UiCommand::OpenForSignIn(ref ns)) if ns == &target_ns),
            "shortcut '{shortcut}' expected OpenForSignIn({target_ns}), got {cmd:?}"
        );
        assert!(app.auth.modal.is_none());
        assert!(app.auth.pending_sign_in.is_some());

        app.apply_worker_update(WorkerUpdate::SessionOpened {
            namespace: target_ns.clone(),
        });
        assert!(app.auth.modal.is_none());
        assert!(app.take_pending_auth_command().is_none());
        app.apply_worker_update(WorkerUpdate::AccountsLoaded {
            accounts: vec![],
            namespaces: vec![],
            revisions: Default::default(),
            error: None,
        });
        assert!(app.auth.pending_sign_in.is_none());

        match shortcut {
            'c' => {
                assert!(matches!(app.auth.modal, Some(AuthModal::PhoneInput { .. })));
                assert!(app.take_pending_auth_command().is_none());
            }
            'Q' => {
                assert!(matches!(app.auth.modal, Some(AuthModal::QrLogin { .. })));
                assert!(app.auth_pending());
                assert!(matches!(
                    app.take_pending_auth_command(),
                    Some(UiCommand::LoginQrStart { .. })
                ));
            }
            'i' => {
                assert!(matches!(
                    app.auth.modal,
                    Some(AuthModal::TdataImport { .. })
                ));
                assert!(app.take_pending_auth_command().is_none());
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn new_namespace_modal_rejects_invalid_and_authenticated_names_inline() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut app = mono_app();
    app.accounts.entries[0].authenticated = true;
    app.accounts.entries.push(crate::state::AccountEntry {
        namespace: Namespace::new("work").expect("work"),
        authenticated: true,
        app_kind: "builtin".to_string(),
        home_dc: 2,
        user_id: Some(77),
        username: Some("worker".to_string()),
    });

    app.handle_key(key(KeyCode::Char('c')));
    assert!(matches!(
        app.auth.modal,
        Some(AuthModal::NewNamespace { .. })
    ));

    // Empty name fails Namespace::new validation without switching.
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    assert!(app.auth.error.is_some());
    assert!(app.status.is_none());
    assert!(app.auth.pending_sign_in.is_none());
    assert!(matches!(
        app.auth.modal,
        Some(AuthModal::NewNamespace { .. })
    ));

    // Invalid syntax fails Namespace::new validation without switching.
    assert!(app.handle_paste("bad..ns"));
    assert!(
        app.auth.error.is_none(),
        "editing clears prior validation error"
    );
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    assert!(
        app.auth
            .error
            .as_deref()
            .is_some_and(|err| err.contains(".."))
    );
    assert!(app.status.is_none());
    assert!(app.auth.pending_sign_in.is_none());

    // Existing authenticated namespace is rejected inline without switching.
    app.auth.modal = Some(AuthModal::NewNamespace {
        name: "work".to_string(),
        intent: crate::state::SignInIntent::PhoneInput,
    });
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    assert!(
        app.auth
            .error
            .as_deref()
            .is_some_and(|err| err.contains("already signed in"))
    );
    assert!(app.status.is_none());
    assert_eq!(app.active_namespace, Namespace::default());
    assert!(app.auth.pending_sign_in.is_none());
}

async fn with_profile_revision() -> TuiApp {
    let mut app = mono_app();
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = tdl_storage::StorageHandle::open_in_dir(dir.path())
        .await
        .expect("storage");
    let ns = app.active_namespace.clone();
    let mut record = tdl_storage::NamespaceRecord::new(ns.clone(), "builtin", None, 2, 1);
    record.user_id = Some(42);
    storage
        .upsert_namespace_profile(record)
        .await
        .expect("profile");
    let rev = storage.session_revision(&ns).await.expect("revision");
    storage.shutdown().await.expect("shutdown");
    app.accounts.revisions.insert(ns, rev);
    app.accounts.entries[0].user_id = Some(42);
    app
}

#[tokio::test]
async fn credential_less_profile_recovery_chains_local_cleanup_into_sign_in() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

    for shortcut in ['c', 'Q', 'i'] {
        let mut app = with_profile_revision().await;

        let _ = app.handle_key(key(KeyCode::Char(shortcut)));
        assert!(matches!(
            app.auth.modal,
            Some(AuthModal::ConfirmLogout {
                next_sign_in: Some(_),
                ..
            })
        ));

        let Some(UiCommand::ClearProfile {
            req_id,
            namespace,
            revision,
        }) = app.handle_key(key(KeyCode::Char('y')))
        else {
            panic!("expected a local profile cleanup");
        };
        assert_eq!(namespace, app.active_namespace);
        assert_eq!(app.accounts.revisions.get(&namespace), Some(&revision));
        assert!(app.auth.modal.is_none());
        assert!(app.auth.pending_sign_in.is_some());

        app.apply_worker_update(WorkerUpdate::ProfileCleared { namespace, req_id });
        assert!(app.auth.modal.is_none());
        assert!(app.take_pending_auth_command().is_none());
        app.apply_worker_update(WorkerUpdate::AccountsLoaded {
            accounts: vec![],
            namespaces: vec![],
            revisions: Default::default(),
            error: None,
        });
        assert!(app.auth.pending_sign_in.is_none());
        match shortcut {
            'c' => assert!(matches!(app.auth.modal, Some(AuthModal::PhoneInput { .. }))),
            'Q' => {
                assert!(matches!(app.auth.modal, Some(AuthModal::QrLogin { .. })));
                assert!(matches!(
                    app.take_pending_auth_command(),
                    Some(UiCommand::LoginQrStart { .. })
                ));
            }
            'i' => assert!(matches!(
                app.auth.modal,
                Some(AuthModal::TdataImport { .. })
            )),
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn pending_sign_in_intent_clears_on_esc_manual_navigation_and_worker_errors() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let work = Namespace::new("work").expect("work");

    let start_pending_switch = || {
        let mut app = mono_app();
        app.accounts.entries[0].authenticated = true;
        app.handle_key(key(KeyCode::Char('c')));
        app.handle_paste("work");
        let cmd = app.handle_key(key(KeyCode::Enter));
        assert!(matches!(cmd, Some(UiCommand::OpenForSignIn(_))));
        assert!(app.auth.pending_sign_in.is_some());
        app
    };

    // 1. Esc in normal mode cancels pending sign-in.
    let mut app = start_pending_switch();
    app.handle_key(key(KeyCode::Esc));
    assert!(app.auth.pending_sign_in.is_none());
    app.apply_worker_update(WorkerUpdate::SessionOpened {
        namespace: work.clone(),
    });
    assert!(app.auth.modal.is_none());

    // 2. Manual view switch cancels pending sign-in.
    let mut app = start_pending_switch();
    app.handle_key(key(KeyCode::Char('1')));
    assert!(app.auth.pending_sign_in.is_none());
    app.apply_worker_update(WorkerUpdate::SessionOpened {
        namespace: work.clone(),
    });
    assert!(app.auth.modal.is_none());

    // 3. Manual namespace switch cancels pending sign-in.
    let mut app = start_pending_switch();
    let other = Namespace::new("other").expect("other");
    let _ = app.switch_namespace(other.clone());
    assert!(app.auth.pending_sign_in.is_none());
    app.apply_worker_update(WorkerUpdate::SessionOpened { namespace: other });
    assert!(app.auth.modal.is_none());

    // 4. NamespaceSwitchFailed cancels pending sign-in and sets error banner.
    let mut app = start_pending_switch();
    app.apply_worker_update(WorkerUpdate::NamespaceSwitchFailed {
        requested: work.clone(),
        active_namespace: Namespace::default(),
        message: "switch failed".to_string(),
    });
    assert!(app.auth.pending_sign_in.is_none());
    assert!(app.auth.modal.is_none());
    assert!(app.status.as_ref().is_some_and(|s| s.is_error));

    // 5. SessionChanged cancels pending sign-in.
    let mut app = start_pending_switch();
    app.apply_worker_update(WorkerUpdate::SessionChanged { namespace: work });
    assert!(app.auth.pending_sign_in.is_none());

    // 6. LogoutFailed cancels pending sign-in and sets error banner.
    let mut app = with_profile_revision().await;
    app.handle_key(key(KeyCode::Char('c')));
    app.handle_key(key(KeyCode::Char('y')));
    assert!(app.auth.pending_sign_in.is_some());
    app.apply_worker_update(WorkerUpdate::LogoutFailed {
        namespace: Namespace::default(),
        message: "logout failed".to_string(),
    });
    assert!(app.auth.pending_sign_in.is_none());
    assert!(app.auth.modal.is_none());
    assert!(app.status.as_ref().is_some_and(|s| s.is_error));
}

#[test]
fn fresh_account_data_prevents_login_over_an_existing_session() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut app = mono_app();
    app.accounts.entries[0].authenticated = true;
    app.handle_key(key(KeyCode::Char('Q')));
    app.handle_paste("work");
    app.handle_key(key(KeyCode::Enter));
    let namespace = app.active_namespace.clone();
    app.apply_worker_update(WorkerUpdate::SessionOpened {
        namespace: namespace.clone(),
    });
    assert!(app.auth.modal.is_none());
    let mut record = tdl_storage::NamespaceRecord::new(namespace, "builtin", None, 2, 1);
    record.user_id = Some(42);
    app.apply_worker_update(WorkerUpdate::AccountsLoaded {
        accounts: vec![record.into()],
        namespaces: vec![],
        revisions: Default::default(),
        error: None,
    });
    assert!(app.auth.modal.is_none());
    assert!(app.take_pending_auth_command().is_none());
    assert!(app.auth.pending_sign_in.is_none());
    assert!(app.active_account_authenticated());
}

#[tokio::test]
async fn recovery_requires_a_verified_profile_at_confirmation() {
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    for case in ["unavailable", "changed", "authenticated"] {
        let mut app = with_profile_revision().await;
        app.handle_key(key('c'));
        match case {
            "unavailable" => app.accounts.error = Some("store unavailable".into()),
            "changed" => app.accounts.revisions.clear(),
            _ => app.accounts.entries[0].authenticated = true,
        }
        assert!(matches!(
            app.handle_key(key('y')),
            Some(UiCommand::RefreshAll)
        ));
        assert!(app.auth.pending_sign_in.is_none());
        assert!(app.status.as_ref().is_some_and(|s| s.is_error));
    }
    let mut app = with_profile_revision().await;
    app.accounts.error = Some("unavailable".into());
    app.handle_key(key('Q'));
    assert!(app.auth.modal.is_none());
    assert!(app.status.as_ref().is_some_and(|s| s.is_error));
}

#[tokio::test]
async fn failed_backend_reset_cancels_deferred_login() {
    let mut app = with_profile_revision().await;
    for c in ['Q', 'y'] {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    assert!(app.auth.pending_sign_in.is_some());
    app.apply_worker_update(WorkerUpdate::SessionReopenRequired {
        namespace: app.active_namespace.clone(),
        message: "could not reopen account".into(),
    });
    assert!(app.accounts.session_changed);
    assert!(app.auth.pending_sign_in.is_none());
    assert!(app.take_pending_auth_command().is_none());
    assert!(app.status.as_ref().is_some_and(|s| s.is_error));
}

#[test]
fn unverified_account_refresh_does_not_start_deferred_qr_login() {
    let mut app = mono_app();
    app.accounts.entries[0].authenticated = true;
    app.handle_key(KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::NONE));
    app.handle_paste("work");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.apply_worker_update(WorkerUpdate::SessionOpened {
        namespace: app.active_namespace.clone(),
    });
    app.apply_worker_update(WorkerUpdate::AccountsLoaded {
        accounts: vec![],
        namespaces: vec![],
        revisions: Default::default(),
        error: Some("store unavailable".into()),
    });
    assert!(app.auth.modal.is_none());
    assert!(app.auth.pending_sign_in.is_none());
    assert!(app.take_pending_auth_command().is_none());
    assert!(app.status.as_ref().is_some_and(|s| s.is_error));
}

#[tokio::test]
async fn old_cleanup_cannot_start_a_new_sign_in_for_the_same_namespace() {
    let mut app = with_profile_revision().await;
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let confirm = |app: &mut TuiApp, shortcut| {
        app.handle_key(key(KeyCode::Char(shortcut)));
        let Some(UiCommand::ClearProfile { req_id, .. }) = app.handle_key(key(KeyCode::Char('y')))
        else {
            panic!("expected local cleanup");
        };
        req_id
    };
    let first = confirm(&mut app, 'c');
    app.handle_key(key(KeyCode::Esc));
    let second = confirm(&mut app, 'Q');
    assert_ne!(first, second);
    let namespace = app.active_namespace.clone();
    app.apply_worker_update(WorkerUpdate::ProfileCleared {
        namespace: namespace.clone(),
        req_id: first,
    });
    assert!(app.auth.pending_sign_in.is_some());
    assert!(app.auth.modal.is_none());
    assert!(app.take_pending_auth_command().is_none());
    app.apply_worker_update(WorkerUpdate::SessionReopenRequired {
        namespace,
        message: "profile changed".into(),
    });
    assert!(app.auth.pending_sign_in.is_none());
    assert!(app.take_pending_auth_command().is_none());
}

#[tokio::test]
async fn restored_account_list_cannot_replace_an_actual_backend_reopen() {
    let mut app = with_profile_revision().await;
    let namespace = app.active_namespace.clone();
    let mut restored = tdl_storage::NamespaceRecord::new(namespace.clone(), "builtin", None, 2, 1);
    restored.user_id = Some(42);
    app.apply_worker_update(WorkerUpdate::SessionReopenRequired {
        namespace: namespace.clone(),
        message: "Profile cleanup failed".into(),
    });
    app.apply_worker_update(WorkerUpdate::AccountsLoaded {
        accounts: vec![restored.into()],
        namespaces: vec![],
        revisions: Default::default(),
        error: None,
    });
    assert!(app.accounts.entries.is_empty());
    assert!(app.accounts.session_changed);
    assert!(
        matches!(app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), Some(UiCommand::SwitchNamespace(ns)) if ns == namespace)
    );
    app.apply_worker_update(WorkerUpdate::SessionOpened { namespace });
    assert!(!app.accounts.session_changed);
}

#[tokio::test]
async fn account_restored_during_reopen_prevents_deferred_qr_login() {
    let mut app = with_profile_revision().await;
    let key = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);
    app.handle_key(key('Q'));
    let Some(UiCommand::ClearProfile {
        req_id, namespace, ..
    }) = app.handle_key(key('y'))
    else {
        panic!("expected cleanup");
    };
    app.apply_worker_update(WorkerUpdate::ProfileCleared {
        namespace: namespace.clone(),
        req_id,
    });
    assert!(app.auth.modal.is_none());
    assert!(app.take_pending_auth_command().is_none());
    let mut restored = tdl_storage::NamespaceRecord::new(namespace, "builtin", None, 2, 1);
    restored.user_id = Some(42);
    app.apply_worker_update(WorkerUpdate::AccountsLoaded {
        accounts: vec![restored.into()],
        namespaces: vec![],
        revisions: Default::default(),
        error: None,
    });
    assert!(app.auth.pending_sign_in.is_none());
    assert!(app.auth.modal.is_none());
    assert!(app.take_pending_auth_command().is_none());
    assert!(
        app.status
            .as_ref()
            .is_some_and(|s| s.message.contains("already signed in"))
    );
}

#[tokio::test]
async fn stale_cleanup_leaves_an_unrelated_confirmation_open() {
    let mut app = with_profile_revision().await;
    let other = Namespace::new("other").expect("namespace");
    app.auth.modal = Some(AuthModal::ConfirmLogout {
        namespace: other.clone(),
        revision: None,
        next_sign_in: None,
    });
    app.apply_worker_update(WorkerUpdate::ProfileCleared {
        namespace: app.active_namespace.clone(),
        req_id: 7,
    });
    assert!(
        matches!(app.auth.modal, Some(AuthModal::ConfirmLogout {namespace, ..}) if namespace == other)
    );
}

#[test]
fn a_failed_inventory_cannot_start_sign_in_for_a_synthetic_account() {
    for shortcut in ['c', 'Q', 'i'] {
        let mut app = mono_app();
        app.apply_worker_update(WorkerUpdate::AccountsLoaded {
            accounts: vec![],
            namespaces: vec![],
            revisions: Default::default(),
            error: Some("account store unavailable".into()),
        });
        let action = app.handle_key(KeyEvent::new(KeyCode::Char(shortcut), KeyModifiers::NONE));
        assert!(!matches!(action, Some(UiCommand::LoginQrStart { .. })));
        assert!(app.auth.modal.is_none(), "shortcut {shortcut}");
        assert!(app.auth.pending_sign_in.is_none());
        assert!(
            app.status
                .as_ref()
                .is_some_and(|s| s.is_error && s.message.contains("Refresh"))
        );
    }
}

fn render_screen(app: &mut TuiApp) -> (String, String) {
    let mut term =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 26)).expect("terminal");
    term.draw(|f| crate::render(f, app)).expect("draw");
    let buf = term.backend().buffer();
    let rows: Vec<String> = (0..buf.area.height)
        .map(|y| {
            let mut row = String::new();
            let mut x = 0;
            while x < buf.area.width {
                let sym = buf[(x, y)].symbol();
                row.push_str(sym);
                let w = crate::text::display_width(sym).max(1);
                x = x.saturating_add(u16::try_from(w).unwrap_or(1));
            }
            row
        })
        .collect();
    let footer = rows.last().cloned().unwrap_or_default();
    (rows.join("\n"), footer)
}

#[test]
fn phone_signin_modal_error_lifecycle_en() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut app = mono_app();

    // Open phone sign-in and submit blank -> inline modal error, footer intact.
    app.handle_key(key(KeyCode::Char('c')));
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    assert_eq!(app.auth.error.as_deref(), Some("Enter a phone number."));
    assert!(app.status.is_none());
    let (screen, footer) = render_screen(&mut app);
    assert!(screen.contains("Enter a phone number."), "{screen}");
    assert!(!footer.contains("Enter a phone number."), "{footer}");

    // Typing clears the inline validation error.
    app.handle_key(key(KeyCode::Char('+')));
    assert!(app.auth.error.is_none());
    assert!(app.handle_paste("15550100"));

    // Submit phone -> failure stays in modal only.
    let Some(UiCommand::LoginCodeStart { req_id, .. }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected LoginCodeStart");
    };
    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: Namespace::default(),
        req_id,
        message: "PHONE_NUMBER_INVALID".to_string(),
    });
    assert_eq!(app.auth.error.as_deref(), Some("PHONE_NUMBER_INVALID"));
    assert!(app.status.is_none());
    let (screen, footer) = render_screen(&mut app);
    assert!(screen.contains("✗ PHONE_NUMBER_INVALID"), "{screen}");
    assert!(!footer.contains("PHONE_NUMBER_INVALID"), "{footer}");

    // Edit clears error, and retry renders spinner without stale error above it.
    app.handle_key(key(KeyCode::Backspace));
    assert!(app.auth.error.is_none());
    app.handle_key(key(KeyCode::Char('1')));
    let Some(UiCommand::LoginCodeStart { req_id: req2, .. }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected retry LoginCodeStart");
    };
    let (screen, _) = render_screen(&mut app);
    assert!(screen.contains("Waiting for Telegram…"), "{screen}");
    assert!(!screen.contains("PHONE_NUMBER_INVALID"), "{screen}");

    // Failure + Esc + view-switch keeps footer shortcuts visible across views.
    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: Namespace::default(),
        req_id: req2,
        message: "FLOOD_WAIT_30".to_string(),
    });
    assert!(app.auth.error.is_some());
    app.handle_key(key(KeyCode::Esc));
    assert!(app.auth.modal.is_none());
    assert!(app.auth.error.is_none());
    assert!(app.status.is_none());
    let (_, footer) = render_screen(&mut app);
    assert!(footer.contains("c sign in"), "{footer}");
    assert!(!footer.contains("FLOOD_WAIT_30"), "{footer}");

    app.handle_key(key(KeyCode::Char('1')));
    assert_eq!(app.active_view, TuiView::Transfers);
    let (_, footer) = render_screen(&mut app);
    assert!(footer.contains("p pause"), "{footer}");
    assert!(!footer.contains("FLOOD_WAIT_30"), "{footer}");

    // Success path including blank CodeInput submit and paste recovery.
    app.handle_key(key(KeyCode::Char('c')));
    assert!(app.handle_paste("+15550101"));
    let Some(UiCommand::LoginCodeStart { req_id: req3, .. }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected LoginCodeStart");
    };
    app.apply_worker_update(WorkerUpdate::AuthCodeSent {
        namespace: Namespace::default(),
        req_id: req3,
        token: tdl_protocol::CodeToken {
            phone: "+15550101".to_string(),
            phone_code_hash: "hash".to_string(),
        },
    });
    assert!(app.auth.error.is_none());
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    assert_eq!(app.auth.error.as_deref(), Some("Enter the login code."));
    assert!(app.handle_paste("12345"));
    assert!(app.auth.error.is_none());
    let Some(UiCommand::LoginCodeComplete {
        req_id: code_req, ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected LoginCodeComplete");
    };
    app.apply_worker_update(WorkerUpdate::AuthCompleted {
        req_id: code_req,
        info: tdl_engine::AuthSessionInfo {
            namespace: Namespace::default(),
            user_id: 42,
            username: Some("alice".to_string()),
            first_name: None,
            last_name: None,
            is_bot: false,
            home_dc: 2,
        },
    });
    assert!(app.auth.modal.is_none());
    assert!(app.auth.error.is_none());
    assert!(
        app.status
            .as_ref()
            .is_some_and(|s| !s.is_error && s.message.contains("Authenticated"))
    );
}

#[test]
fn tdata_import_modal_error_lifecycle_zh() {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut app = mono_app();

    // Open tdata import, paste a Chinese path, and inspect an empty folder.
    app.handle_key(key(KeyCode::Char('i')));
    assert!(app.handle_paste("/tmp/桌面/电报数据"));
    let Some(UiCommand::InspectTdata {
        req_id: inspect_req,
        ..
    }) = app.handle_key(key(KeyCode::F(2)))
    else {
        panic!("expected InspectTdata");
    };
    app.apply_worker_update(WorkerUpdate::TdataInspected {
        namespace: Namespace::default(),
        req_id: inspect_req,
        inspection: TdataInspection {
            tdata_dir: PathBuf::from("/tmp/桌面/电报数据"),
            accounts: Vec::new(),
        },
    });
    let (screen, _) = render_screen(&mut app);
    assert!(
        screen.contains("No accounts found in this tdata folder."),
        "{screen}"
    );

    // Import failure with Chinese error renders inside modal, not footer.
    let Some(UiCommand::ImportTdata {
        req_id: import_req, ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected ImportTdata");
    };
    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: Namespace::default(),
        req_id: import_req,
        message: "导入失败：密码错误".to_string(),
    });
    assert_eq!(app.auth.error.as_deref(), Some("导入失败：密码错误"));
    assert!(app.status.is_none());
    let (screen, footer) = render_screen(&mut app);
    assert!(screen.contains("✗ 导入失败：密码错误"), "{screen}");
    assert!(!footer.contains("导入失败：密码错误"), "{footer}");

    // Paste clears error and retry renders spinner without stale error.
    assert!(app.handle_paste("/备份"));
    assert!(app.auth.error.is_none());
    let Some(UiCommand::ImportTdata {
        req_id: retry_req, ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected retry ImportTdata");
    };
    let (screen, _) = render_screen(&mut app);
    assert!(screen.contains("Waiting for Telegram…"), "{screen}");
    assert!(!screen.contains("导入失败：密码错误"), "{screen}");

    // Failure + Esc + view-switch leaves footer shortcuts intact across views.
    app.apply_worker_update(WorkerUpdate::AuthFailed {
        namespace: Namespace::default(),
        req_id: retry_req,
        message: "导入失败：目录不可读".to_string(),
    });
    app.handle_key(key(KeyCode::Esc));
    assert!(app.auth.modal.is_none());
    assert!(app.auth.error.is_none());
    assert!(app.status.is_none());
    let (_, footer) = render_screen(&mut app);
    assert!(footer.contains("i import"), "{footer}");
    assert!(!footer.contains("导入失败：目录不可读"), "{footer}");

    app.handle_key(key(KeyCode::Char('1')));
    assert_eq!(app.active_view, TuiView::Transfers);
    let (_, footer) = render_screen(&mut app);
    assert!(footer.contains("p pause"), "{footer}");
    assert!(!footer.contains("导入失败：目录不可读"), "{footer}");

    // Re-open and succeed.
    app.handle_key(key(KeyCode::Char('i')));
    assert!(app.handle_paste("/tmp/桌面/电报数据"));
    let Some(UiCommand::ImportTdata { req_id: ok_req, .. }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected ImportTdata");
    };
    app.apply_worker_update(WorkerUpdate::TdataImported {
        req_id: ok_req,
        outcome: tdl_engine::TdataImportOutcome {
            tdata_dir: PathBuf::from("/tmp/桌面/电报数据"),
            account_index: 0,
            file_key: "key".to_string(),
            desktop_logged_out: false,
            session: tdl_engine::AuthSessionInfo {
                namespace: Namespace::default(),
                user_id: 77,
                username: None,
                first_name: None,
                last_name: None,
                is_bot: false,
                home_dc: 2,
            },
        },
    });
    assert!(app.auth.modal.is_none());
    assert!(app.auth.error.is_none());
    assert!(
        app.status
            .as_ref()
            .is_some_and(|s| !s.is_error && s.message.contains("Imported tdata account 77"))
    );
}
