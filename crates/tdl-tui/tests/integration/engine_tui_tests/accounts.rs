use super::*;

#[tokio::test]
async fn logout_confirmation_cannot_revoke_a_replaced_inactive_session() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend, storage) = setup_test_engine_with_backend(Some(&cluster)).await;
    let ns = Namespace::new("work").expect("namespace");
    let profile = tdl_core::AppProfile::builtin();
    storage
        .save_session_split_with_proxy(
            engine.secrets(),
            &ns,
            &profile,
            (Some(9001), None),
            &cluster.build_client_session().export_snapshot(),
            100,
        )
        .await
        .expect("original account");
    let cfg = TuiConfig {
        initial_view: TuiView::Accounts,
        ..Default::default()
    };
    let cancel = CancelToken::new();
    let mut worker = spawn_worker_with_backend(
        Arc::clone(&engine),
        Some(backend),
        None,
        storage.clone(),
        cfg.clone(),
        cancel.clone(),
    );
    let mut app = TuiApp::new(cfg, TuiTheme::from_mode(TuiColorMode::Mono));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !app.accounts.entries.iter().any(|a| a.user_id == Some(9001)) {
            app.apply_worker_update(worker.update_rx.recv().await.expect("accounts"));
        }
    })
    .await
    .expect("load accounts");
    app.accounts.selected = app
        .accounts
        .entries
        .iter()
        .position(|a| a.namespace == ns)
        .expect("work");
    let key = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);
    assert!(app.handle_key(key('L')).is_none());
    assert!(
        matches!(&app.auth.modal, Some(tdl_tui::AuthModal::ConfirmLogout {namespace, ..}) if namespace == &ns)
    );

    let other = StorageHandle::open_in_dir(&tmp.path().join("state"))
        .await
        .expect("second process");
    other
        .save_session_split_with_proxy(
            engine.secrets(),
            &ns,
            &profile,
            (Some(9002), None),
            &cluster.build_client_session().export_snapshot(),
            101,
        )
        .await
        .expect("replace inactive account");
    let revision = other
        .session_revision(&ns)
        .await
        .expect("replacement revision");
    cluster.clear_audit_log().await;
    worker
        .cmd_tx
        .send(app.handle_key(key('y')).expect("confirmation"))
        .await
        .expect("logout");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match worker.update_rx.recv().await.expect("logout result") {
                WorkerUpdate::LoggedOut(_) => panic!("logged out the replacement"),
                WorkerUpdate::StatusBanner {
                    is_error: true,
                    message,
                    ..
                } => {
                    assert!(message.contains("changed"), "{message}");
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("reject stale confirmation");
    assert_eq!(
        other.session_revision(&ns).await.expect("revision"),
        revision
    );
    assert_eq!(
        engine
            .secrets()
            .load_account(&ns)
            .expect("credentials")
            .user_id,
        Some(9002)
    );
    assert!(
        cluster
            .audit_log()
            .await
            .iter()
            .all(|e| e.rpc_name != "auth.logOut")
    );
    // A fresh confirmation of the newly displayed session still works.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !app.accounts.entries.iter().any(|a| a.user_id == Some(9002)) {
            app.apply_worker_update(worker.update_rx.recv().await.expect("refresh accounts"));
        }
        app.accounts.selected = app
            .accounts
            .entries
            .iter()
            .position(|a| a.namespace == ns)
            .expect("work");
        assert!(app.handle_key(key('L')).is_none());
        worker
            .cmd_tx
            .send(app.handle_key(key('y')).expect("confirm again"))
            .await
            .expect("logout");
        loop {
            if let WorkerUpdate::LoggedOut(summary) = worker.update_rx.recv().await.expect("result")
            {
                assert_eq!(summary.namespace, ns);
                assert!(summary.remote_logged_out && summary.local_purged);
                break;
            }
        }
    })
    .await
    .expect("logout after refresh");
    assert!(engine.secrets().load_account(&ns).is_err());
    cancel.cancel();
    worker.join_handle.await.expect("worker exit");
    other.shutdown().await.expect("second process exit");
}

#[tokio::test]
async fn external_session_replacement_requires_reopening_before_more_chat_queries() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let first = MockTelegramCluster::start().await;
    first.seed_default_e2e().await;
    let second = MockTelegramCluster::start().await;
    second
        .seed_channel(MockChannelSpec {
            id: 3100,
            access_hash: 3101,
            title: "Replacement".into(),
            username: None,
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("state");
    let storage = StorageHandle::open_in_dir(&dir).await.expect("storage");
    let secrets = SecretStore::open(&dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let ns = Namespace::default();
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &tdl_core::AppProfile::builtin(),
            (Some(1001), None),
            &first.build_client_session().export_snapshot(),
            100,
        )
        .await
        .expect("initial account");
    let cancel = CancelToken::new();
    let config = EngineConfig::from_app_config(AppConfig {
        data_dir: dir.clone(),
        ..Default::default()
    })
    .expect("config");
    let (engine, backend) = EngineHandle::open_for_namespace(
        config,
        storage.clone(),
        secrets.clone(),
        Default::default(),
        &cancel,
    )
    .await
    .expect("open account");
    let cfg = TuiConfig {
        initial_view: TuiView::Chats,
        ..Default::default()
    };
    let mut worker = spawn_worker_with_backend(
        Arc::new(engine),
        Some(backend),
        None,
        storage,
        cfg.clone(),
        cancel.clone(),
    );
    let mut app = TuiApp::new(cfg, TuiTheme::from_mode(TuiColorMode::Mono));
    tokio::time::timeout(Duration::from_secs(5), async {
        while app.chats.dialogs.is_empty() {
            app.apply_worker_update(worker.update_rx.recv().await.expect("initial dialogs"));
        }
    })
    .await
    .expect("load original dialogs");
    let old = app.chats.dialogs[0].dialog.clone();
    let replacement = StorageHandle::open_in_dir(&dir)
        .await
        .expect("second process");
    replacement
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &tdl_core::AppProfile::builtin(),
            (Some(9002), None),
            &second.build_client_session().export_snapshot(),
            101,
        )
        .await
        .expect("replace account");
    first.clear_audit_log().await;
    worker
        .cmd_tx
        .send(UiCommand::LoadChatMedia {
            before: 0,
            peer: old.peer.clone(),
            is_forum: false,
        })
        .await
        .expect("request stale history");
    let update = tokio::time::timeout(Duration::from_secs(5), worker.update_rx.recv())
        .await
        .expect("detect replacement")
        .expect("worker response");
    app.apply_worker_update(update);
    assert!(app.chats.dialogs.is_empty(), "stale chat still visible");
    assert!(
        first.audit_log().await.is_empty(),
        "queried the old account"
    );
    app.apply_worker_update(WorkerUpdate::DialogsLoaded {
        namespace: ns.clone(),
        dialogs: vec![old],
        error: None,
    });
    assert!(
        app.chats.dialogs.is_empty(),
        "late reply restored stale dialogs"
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 20)).expect("terminal");
    terminal
        .draw(|f| render(f, &mut app))
        .expect("reopen prompt");
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        screen.contains("Session changed") && screen.contains("Enter"),
        "{screen}"
    );
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE))
            .is_none()
    );
    let reopen = app
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .expect("reopen");
    worker.cmd_tx.send(reopen).await.expect("reopen command");
    tokio::time::timeout(Duration::from_secs(5), async {
        while app.chats.dialogs.is_empty() {
            app.apply_worker_update(worker.update_rx.recv().await.expect("replacement dialogs"));
        }
    })
    .await
    .expect("reload replacement");
    assert_eq!(app.chats.dialogs[0].dialog.title, "Replacement");
    // Periodic task refreshes must detect a replacement even when the user
    // never opens Chats again and the same owner signs in.
    replacement
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &tdl_core::AppProfile::builtin(),
            (Some(9002), None),
            &second.build_client_session().export_snapshot(),
            102,
        )
        .await
        .expect("refresh session");
    worker
        .cmd_tx
        .send(UiCommand::RefreshTasks)
        .await
        .expect("refresh");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !app.chats.dialogs.is_empty() {
            app.apply_worker_update(worker.update_rx.recv().await.expect("detect stale session"));
        }
    })
    .await
    .expect("periodic refresh must clear the old account");
    assert!(app.accounts.entries.is_empty());
    cancel.cancel();
    worker.join_handle.await.expect("worker exit");
    replacement.shutdown().await.expect("second process exit");
}

#[tokio::test]
async fn switch_namespace_clears_stale_dialogs_and_rebinds_worker_engine() {
    let cluster_a = MockTelegramCluster::start().await;
    cluster_a
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 111,
            title: "Default Private Chat".to_string(),
            username: Some("defaultchat".to_string()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let cluster_b = MockTelegramCluster::start().await;
    cluster_b
        .seed_channel(MockChannelSpec {
            id: 3002,
            access_hash: 222,
            title: "Work Secret Channel".to_string(),
            username: Some("workchat".to_string()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let (tmp, engine, initial_backend, storage) =
        setup_test_engine_with_backend(Some(&cluster_a)).await;
    let ns_work = Namespace::new("work").expect("work ns");

    // Persist authenticated session for `work` pointing at `cluster_b` in the shared store.
    storage
        .save_session_split_with_proxy(
            engine.secrets(),
            &ns_work,
            &tdl_core::AppProfile::builtin(),
            (Some(9002), None),
            &cluster_b.build_client_session().export_snapshot(),
            1_700_000_000,
        )
        .await
        .expect("persist work session");

    let cfg = TuiConfig {
        download_dir: tmp.path().join("downloads"),
        ..TuiConfig::default()
    };
    let cancel = CancelToken::new();
    let mut worker = spawn_worker_with_backend(
        Arc::clone(&engine),
        Some(initial_backend),
        Some("127.0.0.1:1".to_string()),
        storage.clone(),
        cfg.clone(),
        cancel.clone(),
    );
    let mut app = TuiApp::new(cfg, TuiTheme::from_mode(TuiColorMode::Color));

    // 1. Load dialogs on initial `default` namespace -> sees `cluster_a`'s chat.
    worker
        .cmd_tx
        .send(UiCommand::LoadDialogs)
        .await
        .expect("send load dialogs");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while app.chats.dialogs.is_empty() && tokio::time::Instant::now() < deadline {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
    }
    assert_eq!(app.chats.dialogs.len(), 1);
    assert_eq!(app.chats.dialogs[0].dialog.title, "Default Private Chat");

    // 2. Switch to `work`: `TuiApp` immediately purges `default`'s dialogs, and `worker`
    // rebinds its `EngineHandle` to `work` (`cluster_b`) and loads `Work Secret Channel`.
    let sw_cmd = app.switch_namespace(ns_work.clone());
    assert!(
        app.chats.dialogs.is_empty(),
        "stale dialogs must clear immediately"
    );
    assert_eq!(app.active_namespace, ns_work);

    worker.cmd_tx.send(sw_cmd).await.expect("send switch ns");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while app.chats.dialogs.is_empty() && tokio::time::Instant::now() < deadline {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
    }
    assert_eq!(app.chats.dialogs.len(), 1);
    assert_eq!(app.chats.dialogs[0].dialog.title, "Work Secret Channel");

    // 2b. Stale updates from `default` must be ignored while `work` is active.
    app.apply_worker_update(WorkerUpdate::DialogsLoaded {
        namespace: Namespace::default(),
        dialogs: vec![],
        error: None,
    });
    app.apply_engine_event(EngineEvent::TaskAdded {
        task_id: tdl_core::TransferId::new(),
        namespace: Namespace::default(),
        kind: TransferKind::Download,
        total_bytes: 4096,
        destination: None,
    });
    assert_eq!(
        app.chats.dialogs[0].dialog.title, "Work Secret Channel",
        "stale default DialogsLoaded must not overwrite work dialogs"
    );
    assert!(
        app.transfers.live_snapshots.is_empty(),
        "stale default TaskAdded must not leak into work live_snapshots"
    );

    // 2c. Failed switch to a corrupt namespace must NOT kill `work`'s backend or strand the worker.
    let ns_broken = Namespace::new("broken").expect("broken ns");
    storage
        .save_session_split_with_proxy(
            engine.secrets(),
            &ns_broken,
            &tdl_core::AppProfile::builtin(),
            (Some(9999), None),
            &cluster_b.build_client_session().export_snapshot(),
            1_700_000_100,
        )
        .await
        .expect("seed broken session");
    storage
        .save_dc_endpoints(
            &ns_broken,
            &[tdl_storage::DcEndpointRecord {
                dc_id: 1,
                ipv4: "invalid_ipv4_addr".to_string(),
                ipv6: "[::]:0".to_string(),
                media_only_addr: None,
                cdn_addr: None,
            }],
            1_700_000_101,
        )
        .await
        .expect("corrupt broken dc endpoint");

    let fail_cmd = app.switch_namespace(ns_broken);
    worker
        .cmd_tx
        .send(fail_cmd)
        .await
        .expect("send failing switch");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while (app.active_namespace != ns_work || app.chats.dialogs.is_empty())
        && tokio::time::Instant::now() < deadline
    {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
    }
    assert_eq!(
        app.active_namespace, ns_work,
        "failed namespace switch must revert TuiApp active_namespace"
    );
    assert_eq!(
        app.chats.dialogs.len(),
        1,
        "previous namespace backend must remain live after failed switch"
    );
    assert_eq!(app.chats.dialogs[0].dialog.title, "Work Secret Channel");

    // 2d. Verify `configured_ntp` was preserved across namespace switches.
    worker
        .cmd_tx
        .send(UiCommand::RefreshNetworkDiagnostics)
        .await
        .expect("refresh net");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while app.network.doctor_report.is_none() && tokio::time::Instant::now() < deadline {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
    }
    assert_eq!(
        app.network
            .doctor_report
            .as_ref()
            .and_then(|r| r.ntp.configured_server.as_deref()),
        Some("127.0.0.1:1"),
        "configured ntp_server must survive SwitchNamespace"
    );

    // 3. Logging out `work` purges `work` private UI state immediately and keeps it empty.
    worker
        .cmd_tx
        .send(UiCommand::Logout(None))
        .await
        .expect("send logout");
    let mut saw_logout = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_logout && tokio::time::Instant::now() < deadline {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            if let WorkerUpdate::LoggedOut(ref summary) = upd {
                assert_eq!(summary.namespace, ns_work);
                saw_logout = true;
            }
            app.apply_worker_update(upd);
        }
    }
    assert!(saw_logout, "expected LoggedOut for work namespace");
    assert!(
        app.chats.dialogs.is_empty(),
        "LoggedOut must purge active namespace private dialogs"
    );
    assert!(app.transfers.persisted_tasks.is_empty());
    assert!(app.transfers.live_snapshots.is_empty());

    // Drain any follow-up worker updates (AccountsLoaded, TasksLoaded) and confirm dialogs stay empty.
    while let Ok(Some(upd)) =
        tokio::time::timeout(Duration::from_millis(80), worker.update_rx.recv()).await
    {
        app.apply_worker_update(upd);
    }
    assert!(app.chats.dialogs.is_empty());

    cancel.cancel();
    let _ = worker.join_handle.await;
}
