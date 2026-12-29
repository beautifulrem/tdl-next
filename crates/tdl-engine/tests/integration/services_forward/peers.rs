use super::*;

async fn peer_url_cluster() -> MockTelegramCluster {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            200_111,
            "Source Channel",
            Some("srcchan"),
        ))
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            forum: true,
            ..MockChannelSpec::megagroup(2002, 200_222, "Target Channel", Some("targetchan"))
        })
        .await;
    cluster
        .seed_message(MockMessageSpec::new(2001, 11, "hello from source"))
        .await;
    cluster
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_urls_in_forward_resolve_topics_and_reject_invalid_targets() {
    let cluster = peer_url_cluster().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let forward = |target: &str, topic_id| {
        engine.submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/2001/11".into()],
                to: Some(target.into()),
                topic_id,
                mode: ForwardMode::Direct,
                ..Default::default()
            },
            engine.cancel_token(),
        )
    };

    // Valid single-segment peer URLs and message-link targets in forward --to
    for target in [
        "t.me/targetchan",
        "https://t.me/targetchan",
        "http://t.me/targetchan/",
        "telegram.me/targetchan",
        "telegram.dog/targetchan",
        "tg://resolve?domain=targetchan",
        "https://t.me/s/targetchan",
        "https://t.me/c/2002/1",
        "https://t.me/targetchan/1",
    ] {
        cluster.clear_sent_records().await;
        let res = forward(target, None)
            .await
            .unwrap_or_else(|e| panic!("forward --to '{target}' should succeed: {e}"));
        assert_eq!(res.forwarded_count, 1);
        let fwd = cluster.sent_records().await;
        assert_eq!(fwd.len(), 1, "target '{target}'");
        assert_eq!(fwd[0].to_peer_id, Some(2002), "target '{target}'");
    }

    // Peer URL with explicit --topic
    cluster.clear_sent_records().await;
    let route_res = forward("t.me/targetchan", Some(42))
        .await
        .expect("forward with peer URL and topic");
    assert_eq!(route_res.forwarded_count, 1);
    let fwd = cluster.sent_records().await;
    assert_eq!(fwd[0].to_peer_id, Some(2002));
    assert_eq!(fwd[0].reply_to_top_id, Some(42));

    // Invalid targets MUST still fail with InvalidInput (CLI exit 2),
    //    and unknown numeric/username peer targets fail with NotFound (CLI exit 6).
    for invalid in [
        "1 + ",
        "@bad peer",
        "https://example.com/foo",
        "t.me/c/",
        "https://t.me/c/2002",
        "t.me/+invitehash",
    ] {
        let err = forward(invalid, None)
            .await
            .expect_err("invalid forward target must fail");
        assert!(
            matches!(err, EngineError::InvalidInput(_)),
            "expected InvalidInput for '{invalid}', got {err:?}"
        );
    }
    for unknown_peer in ["12345", "nonexistent_peer_xyz"] {
        let err = forward(unknown_peer, None)
            .await
            .expect_err("unknown forward peer must fail");
        assert!(
            matches!(err, EngineError::NotFound(_)),
            "expected NotFound for '{unknown_peer}', got {err:?}"
        );
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_urls_in_upload_and_chat_export() {
    let cluster = peer_url_cluster().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    for (chat, name, payload) in [
        ("t.me/targetchan", "sample.txt", "peer url upload"),
        (
            "https://t.me/targetchan",
            "sample2.txt",
            "peer url upload via chat",
        ),
    ] {
        let file = tmp.path().join(name);
        std::fs::write(&file, payload).expect("write");
        cluster.clear_sent_records().await;
        let result = engine
            .submit_upload(
                UploadOptions {
                    paths: vec![file],
                    chat: Some(chat.into()),
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .unwrap_or_else(|e| panic!("upload --chat {chat}: {e}"));
        assert_eq!(result.uploaded.len(), 1);
        assert_eq!(cluster.sent_records().await[0].to_peer_id, Some(2002));
    }

    let exp = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("t.me/targetchan".into()),
                export_type: ChatExportType::Last { count: 5 },
                output: tmp.path().join("peer_url_export.json"),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("chat export -c t.me/targetchan");
    assert_eq!(exp.chat_id, 2002);

    let users = engine
        .export_users(
            ChatUsersOptions {
                chat: "https://t.me/targetchan".into(),
                output: tmp.path().join("peer_url_users.json"),
                raw: false,
            },
            engine.cancel_token(),
        )
        .await
        .expect("chat users -c https://t.me/targetchan");
    assert_eq!(users.chat_id, 2002);

    for invalid_chat in ["https://example.com/foo", "t.me/c/", "t.me/+invitehash"] {
        let exp_err = engine
            .export_chat(
                ChatExportOptions {
                    chat: Some(invalid_chat.into()),
                    export_type: ChatExportType::Last { count: 5 },
                    output: tmp.path().join("bad_export.json"),
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect_err("invalid chat target must fail");
        assert!(
            matches!(exp_err, EngineError::InvalidInput(_)),
            "expected InvalidInput for export_chat '{invalid_chat}', got {exp_err:?}"
        );
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn shutdown_persisted_resolved_peers_allow_fresh_engine_forward_from_export() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            8101,
            810_111,
            "Persisted Source",
            Some("persistchan"),
        ))
        .await;
    let payload = MockTelegramCluster::deterministic_bytes(512, 0x42);
    cluster.seed_file(9101, payload).await;
    cluster
        .seed_message(MockMessageSpec::new(8101, 11, "hello").with_file(9101, "persist.bin"))
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let token = engine
        .login_code_start("+15550001001")
        .await
        .expect("code start");
    let step = engine
        .login_code_complete(&token, "12345")
        .await
        .expect("code complete");
    assert!(matches!(step, LoginStepOutcome::Success(_)));

    let export_path = tmp.path().join("persistchan.json");
    engine
        .export_chat(
            ChatExportOptions {
                chat: Some("@persistchan".into()),
                export_type: ChatExportType::Last { count: 1 },
                output: export_path.clone(),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("export source channel");

    engine.shutdown().await.expect("shutdown persists peers");
    backend.shutdown().await;

    let data_dir = tmp.path().join("state");
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("reopen storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let (snapshot, _creds) = storage
        .load_session_with_revision(&secrets, &tdl_core::Namespace::default())
        .await
        .expect("load session")
        .0
        .expect("session present");
    assert!(
        snapshot
            .peers
            .iter()
            .any(|p| p.id == 8101 && p.access_hash == Some(810_111)),
        "shutdown did not persist resolved channel peer"
    );

    let app = AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    };
    let mut cfg = EngineConfig::from_app_config(app).expect("engine cfg");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    let backend_cfg = cluster.backend_config(cfg.to_backend_config());
    let backend2 = Arc::new(
        GrammersBackend::connect(Arc::new(TdlSession::from_snapshot(snapshot)), backend_cfg)
            .await
            .expect("connect fresh backend"),
    );
    let engine2 = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend2) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend2) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("open fresh engine");

    cluster.clear_audit_log().await;
    engine2
        .submit_forward(
            ForwardOptions {
                from: vec![export_path.display().to_string()],
                to: Some("me".into()),
                dry_run: true,
                ..Default::default()
            },
            engine2.cancel_token(),
        )
        .await
        .expect("fresh engine forward from export");
    let audit = cluster.audit_log().await;
    assert!(
        !audit
            .iter()
            .any(|e| e.rpc_name == "contacts.resolveUsername"),
        "fresh engine re-resolved username despite persisted peer: {audit:?}"
    );

    cluster.clear_audit_log().await;
    let _ = engine2
        .submit_download(
            DownloadOptions {
                dir: tmp.path().join("dl-from-export"),
                sources: vec![export_path.display().to_string()],
                ..Default::default()
            },
            engine2.cancel_token(),
        )
        .await
        .expect("fresh engine download input from export");
    let audit = cluster.audit_log().await;
    assert!(
        !audit
            .iter()
            .any(|e| e.rpc_name == "contacts.resolveUsername"),
        "fresh engine re-resolved username for download despite persisted peer: {audit:?}"
    );

    engine2.shutdown().await.expect("shutdown fresh");
    backend2.shutdown().await;
}

#[tokio::test]
async fn forward_and_export_chat_avoid_get_dialogs_and_get_blocked_storm() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            200_111,
            "Src 2001",
            Some("src2001"),
        ))
        .await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2002,
            200_222,
            "Dst 2002",
            Some("dst2002"),
        ))
        .await;
    let payload = MockTelegramCluster::deterministic_bytes(8192, 0x61);
    cluster.seed_file(9601, payload).await;
    cluster
        .seed_message(MockMessageSpec::new(2001, 61, "forward me").with_file(9601, "doc.bin"))
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    cluster.clear_audit_log().await;

    let fwd = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/2001/61".into()],
                to: Some("2002".into()),
                mode: ForwardMode::Direct,
                ..ForwardOptions::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("submit_forward");
    assert_eq!(fwd.forwarded_count, 1);

    let exp = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("2001".into()),
                export_type: ChatExportType::Last { count: 5 },
                output: tmp.path().join("export.json"),
                ..ChatExportOptions::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("export_chat");
    assert_eq!(exp.exported_count, 1);

    let audit = cluster.audit_log().await;
    assert!(
        !audit.iter().any(|e| e.rpc_name == "messages.getDialogs"),
        "forward/export_chat must not walk full account dialogs: {audit:?}"
    );
    assert!(
        !audit.iter().any(|e| e.rpc_name == "contacts.getBlocked"),
        "forward/export_chat must not call contacts.getBlocked: {audit:?}"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
