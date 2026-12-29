use super::*;

#[tokio::test]
async fn stale_logged_in_engine_cannot_send_or_log_out_a_replacement() {
    use tdl_core::{TransferKind, TransferState, TransferTask};

    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let (tmp, engine, backend) = setup_engine_with_session(
        cluster.build_unauthed_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;
    let token = engine.login_code_start("+15550001001").await.expect("code");
    let LoginStepOutcome::Success(info) = engine
        .login_code_complete(&token, "12345")
        .await
        .expect("login")
    else {
        panic!("expected login");
    };
    let ns = Namespace::default();
    let other = tdl_storage::StorageHandle::open_in_dir(&tmp.path().join("state"))
        .await
        .expect("second process");
    let replacement_bundle = desktop_bundle(
        &ns,
        Some(info.user_id),
        &cluster.build_client_session().export_snapshot(),
    );
    tdl_storage::BackupManager::import_bundle(&other, engine.secrets(), &replacement_bundle, 101)
        .await
        .expect("replace even with the same owner");
    let source = tmp.path().join("keep.bin");
    fs::write(&source, b"original").expect("source");
    let upload = engine
        .submit_upload(
            tdl_engine::UploadOptions {
                paths: vec![source.clone()],
                remove: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    let logout = engine.logout(None).await;
    assert!(upload.is_err_and(|e| e.to_string().contains("changed")));
    assert!(logout.is_err_and(|e| e.to_string().contains("changed")));
    assert!(source.exists() && cluster.sent_records().await.is_empty());
    let output = tmp.path().join("existing.json");
    fs::write(&output, b"preserve").expect("existing export");
    let chats = engine.list_chats(None, None, &engine.cancel_token()).await;
    let messages = engine
        .export_chat(
            tdl_engine::ChatExportOptions {
                chat: Some("testchannel".into()),
                output: output.clone(),
                all: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    let users = engine
        .export_users(
            tdl_engine::ChatUsersOptions {
                chat: "testchannel".into(),
                output: output.clone(),
                raw: false,
            },
            engine.cancel_token(),
        )
        .await;
    for result in [chats.map(drop), messages.map(drop), users.map(drop)] {
        assert!(
            matches!(result, Err(EngineError::InvalidInput(ref message)) if message.contains("changed")),
            "{result:?}"
        );
    }
    assert_eq!(fs::read(output).expect("existing export"), b"preserve");
    assert!(
        other
            .list_tasks(Some(&ns), None)
            .await
            .expect("tasks")
            .is_empty()
    );
    let mut task = TransferTask::new(ns.clone(), TransferKind::Download, 4096, 100);
    task.state = TransferState::Paused;
    let paths =
        tdl_engine::resolve_download_paths(tmp.path(), Path::new("replacement.bin"), task.id, true)
            .expect("staging");
    task.destination = Some(paths.final_path.as_path().to_owned());
    task.staging_path = Some(paths.part_path.as_path().to_owned());
    fs::write(paths.part_path.as_path(), b"replacement").expect("staged data");
    other.upsert_task(&task).await.expect("replacement task");
    for result in [
        engine.pause_task(task.id).await,
        engine.resume_task(task.id).await,
        engine.cancel_task(task.id).await,
        engine.get_task(task.id).await.map(drop),
    ] {
        assert!(
            matches!(result, Err(EngineError::InvalidInput(ref message)) if message.contains("changed")),
            "{result:?}"
        );
    }
    assert_eq!(other.get_task(task.id).await.expect("row"), Some(task));
    assert_eq!(
        fs::read(paths.part_path.as_path()).expect("read staged data"),
        b"replacement"
    );
    assert_eq!(
        engine
            .secrets()
            .load_account(&ns)
            .expect("still signed in")
            .user_id,
        Some(info.user_id)
    );
    other.shutdown().await.expect("shutdown peer");
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn delayed_logout_cannot_purge_a_new_session_in_the_same_namespace() {
    use tokio::sync::Notify;
    #[derive(Default)]
    struct LogoutGate {
        entered: Notify,
        release: Notify,
    }
    #[async_trait::async_trait]
    impl tdl_testkit::InMemHooks for LogoutGate {
        async fn on_log_out(&self) -> Option<Result<(), tdl_protocol::ProtocolError>> {
            self.entered.notify_one();
            self.release.notified().await;
            Some(Ok(()))
        }
    }
    let cluster = MockTelegramCluster::start().await;
    let snapshot = cluster.build_client_session().export_snapshot();
    for next_user in [1001, 2002] {
        let tmp = tempdir().expect("tempdir");
        let gate = Arc::new(LogoutGate::default());
        let backend = Arc::new(InMemBackend::with_hooks(1, gate.clone()));
        let engine = open_engine(
            tmp.path(),
            EngineConfig::from_app_config(AppConfig {
                data_dir: tmp.path().to_owned(),
                ..AppConfig::default()
            })
            .expect("config"),
            &backend,
        )
        .await;
        let ns = Namespace::default();
        let app = AppProfile::desktop();
        engine
            .storage()
            .save_new_login(
                engine.secrets(),
                &ns,
                &app,
                (test_auth(1001), None),
                &snapshot,
                100,
            )
            .await
            .expect("first session");
        let old = engine.clone();
        let logout = tokio::spawn(async move { old.logout(None).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("logout entered");
        let next_bundle = desktop_bundle(&ns, Some(next_user), &snapshot);
        tdl_storage::BackupManager::import_bundle(
            engine.storage(),
            engine.secrets(),
            &next_bundle,
            100,
        )
        .await
        .expect("new session at the same timestamp");
        let task =
            tdl_core::TransferTask::new(ns.clone(), tdl_core::TransferKind::Download, 2048, 101);
        engine.storage().upsert_task(&task).await.expect("new task");
        gate.release.notify_one();
        let err = logout.await.expect("join").expect_err("stale logout");
        assert!(err.to_string().contains("changed"), "{err}");
        assert_eq!(
            engine.secrets().load_account(&ns).expect("secrets").user_id,
            Some(next_user)
        );
        assert_eq!(
            engine
                .storage()
                .get_namespace(&ns)
                .await
                .expect("query")
                .expect("namespace")
                .user_id,
            Some(next_user)
        );
        assert!(engine.get_task(task.id).await.expect("query").is_some());
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn account_list_namespaces_and_logout_isolation_and_unreachable_graceful() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .configure_auth(|cfg| {
            cfg.enforce_auth_for_self = true;
            cfg.user_id = 42_001;
            cfg.username = Some("active_ns".to_string());
        })
        .await;

    let (_tmp, engine, backend) = setup_engine_with_session(
        cluster.build_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;

    // Empty initially
    let (empty_list, _) = engine
        .list_accounts_with_warnings()
        .await
        .expect("list empty");
    assert!(empty_list.is_empty());
    assert_eq!(format_accounts_json(&empty_list).expect("json"), "[]");

    // Persist active namespace ("default") + secondary namespace ("work") + secretless placeholder ("ghost")
    let snap = engine.backend().snapshot_session().await.expect("snap");
    let default_ns = Namespace::default();
    let work_ns = Namespace::new("work").expect("work ns");
    let ghost_ns = Namespace::new("ghost").expect("ghost ns");
    let profile = AppProfile::desktop();

    engine
        .storage()
        .save_new_login(
            engine.secrets(),
            &default_ns,
            &profile,
            (test_auth(42_001), None),
            &snap,
            1000,
        )
        .await
        .expect("save default");
    engine
        .storage()
        .upsert_namespace_profile(NamespaceRecord {
            namespace: default_ns.clone(),
            app_kind: "desktop".to_string(),
            api_id: Some(2040),
            home_dc: 1,
            user_id: Some(42_001),
            username: Some("active_ns".to_string()),
            first_name: Some("Active".to_string()),
            last_name: None,
            is_bot: false,
            secret_ref: Some(engine.secrets().secret_ref_for(&default_ns)),
            created_at_ms: 1000,
            updated_at_ms: 1000,
        })
        .await
        .expect("upsert default");

    engine
        .storage()
        .save_new_login(
            engine.secrets(),
            &work_ns,
            &profile,
            (test_auth(99_009), None),
            &snap,
            2000,
        )
        .await
        .expect("save work");
    engine
        .storage()
        .upsert_namespace_profile(NamespaceRecord::new(
            ghost_ns.clone(),
            "desktop",
            Some(2040),
            1,
            3000,
        ))
        .await
        .expect("seed ghost");

    let (list, _) = engine.list_accounts_with_warnings().await.expect("list");
    assert_eq!(list.len(), 2, "secretless ghost must be excluded");
    assert_eq!(list[0].namespace, default_ns);
    assert_eq!(list[1].namespace, work_ns);
    assert!(format_accounts_table(&list).contains("active_ns"));
    assert_eq!(
        format_accounts_jsonl(&list).expect("jsonl").lines().count(),
        2
    );

    // Logout non-active namespace ("work"): does NOT revoke active backend session,
    // and emits a warning that the remote session was not revoked
    let mut rx_work = engine.subscribe();
    let out_work = engine.logout(Some(&work_ns)).await.expect("logout work");
    assert!(!out_work.remote_logged_out);
    assert!(out_work.local_purged);
    let mut saw_not_revoked_warn = false;
    while let Ok(ev) = rx_work.try_recv() {
        if let EngineEvent::LogNotice { level, message, .. } = ev
            && level == NoticeLevel::Warn
            && message.contains("was not revoked")
            && message.contains("work")
        {
            saw_not_revoked_warn = true;
        }
    }
    assert!(
        saw_not_revoked_warn,
        "non-active logout must warn that the remote session was not revoked"
    );
    assert!(
        engine
            .backend()
            .get_self_user()
            .await
            .expect("self ok")
            .is_some()
    );
    assert_eq!(
        engine
            .list_accounts_with_warnings()
            .await
            .expect("list")
            .0
            .len(),
        1
    );

    // Logout missing namespace -> NotFound
    let missing_err = engine
        .logout(Some(&Namespace::new("nope").expect("ns")))
        .await
        .expect_err("missing ns");
    assert!(matches!(missing_err, EngineError::NotFound(_)));

    // Logout active namespace ("default"): calls auth.logOut -> revokes key on mock server & purges local
    let out_def = engine.logout(None).await.expect("logout default");
    assert!(out_def.remote_logged_out);
    assert!(out_def.local_purged);
    assert!(
        engine
            .list_accounts_with_warnings()
            .await
            .expect("list")
            .0
            .is_empty()
    );
    let self_after = engine.backend().get_self_user().await;
    assert!(
        self_after.is_err(),
        "AUTH_KEY_UNREGISTERED expected after auth.logOut, got {self_after:?}"
    );

    // Re-save default, shut down backend so remote log_out fails/unreachable -> logout still succeeds gracefully + emits LogNotice(Warn)!
    engine
        .storage()
        .save_new_login(
            engine.secrets(),
            &default_ns,
            &profile,
            (test_auth(42_001), None),
            &snap,
            4000,
        )
        .await
        .expect("resave default");
    let mut rx = engine.subscribe();
    backend.shutdown().await;
    drop(cluster);

    let out_offline = engine
        .logout(None)
        .await
        .expect("logout must succeed locally when remote unreachable");
    assert!(!out_offline.remote_logged_out);
    assert!(out_offline.local_purged);
    assert!(
        engine
            .list_accounts_with_warnings()
            .await
            .expect("list")
            .0
            .is_empty()
    );

    let mut saw_warn = false;
    while let Ok(ev) = rx.try_recv() {
        if let EngineEvent::LogNotice {
            level: NoticeLevel::Warn,
            ..
        } = ev
        {
            saw_warn = true;
        }
    }
    assert!(
        saw_warn,
        "expected LogNotice(Warn) when remote logOut failed"
    );

    engine.shutdown().await.expect("shutdown");
}
