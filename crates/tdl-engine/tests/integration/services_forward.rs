use crate::common::setup_engine;
use std::sync::Arc;
use std::time::Duration;

use tdl_core::{AppConfig, TransferKind, TransferState};
use tdl_engine::{
    CancelToken, ChatExportOptions, ChatExportType, ChatUsersOptions, DownloadOptions,
    EngineConfig, EngineError, EngineEvent, EngineHandle, ForwardMode, ForwardOptions,
    LoginStepOutcome, UploadOptions,
};
use tdl_protocol::{GrammersBackend, MtprotoBackend, TdlSession};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{
    GenericFaultAction, GenericFaultRule, MockChannelSpec, MockMessageExtras, MockMessageSpec,
    MockTelegramCluster,
};

#[tokio::test]
async fn forward_preview_accounts_for_group_wide_restrictions() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    cluster
        .seed_chat(tdl_testkit::MockChatSpec {
            id: 3101,
            title: "Group".into(),
            noforwards: true,
            photo_id: None,
        })
        .await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 1,
                peer_id: 3101,
                text: "hello".into(),
                grouped_id: None,
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
            },
            MockMessageExtras {
                has_media: false,
                noforwards: false,
                ..Default::default()
            },
        )
        .await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let export = tmp.path().join("group.json");
    std::fs::write(
        &export,
        r#"{"type":"chat","id":3101,"messages":[{"type":"message","id":1}]}"#,
    )
    .expect("export");
    let opts = ForwardOptions {
        from: vec![export.display().to_string()],
        to: Some("testchannel".into()),
        mode: ForwardMode::Direct,
        dry_run: true,
        ..Default::default()
    };
    for drop_captions in [false, true] {
        let preview = engine
            .submit_forward(
                ForwardOptions {
                    drop_captions,
                    ..opts.clone()
                },
                engine.cancel_token(),
            )
            .await
            .expect("group preview");
        assert_eq!(preview.dry_run_items.len(), 1);
        assert_eq!(preview.dry_run_items[0].mode, ForwardMode::Clone);
    }
    assert!(cluster.sent_records().await.is_empty());
    let actual = engine
        .submit_forward(
            ForwardOptions {
                dry_run: false,
                ..opts
            },
            engine.cancel_token(),
        )
        .await
        .expect("forward");
    assert_eq!((actual.forwarded_count, actual.cloned_count), (0, 1));
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn forward_direct_clone_fallback_edit_thread_zero_and_zero_staging_leak() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 4001,
            access_hash: 400_111,
            title: "Open Source".into(),
            username: Some("opensource".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 4002,
            access_hash: 400_222,
            title: "Protected Source".into(),
            username: Some("protectedsrc".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: true,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 4003,
            access_hash: 400_333,
            title: "Dest Forum".into(),
            username: Some("destforum".into()),
            broadcast: false,
            megagroup: true,
            forum: true,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let payload = MockTelegramCluster::deterministic_bytes(8192, 0x42);
    cluster.seed_file(8001, payload.clone()).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 10,
            peer_id: 4001,
            grouped_id: None,
            text: "open msg".into(),
            file_id: 8001,
            file_name: "open.bin".into(),
            dc_id: 1,
        })
        .await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 20,
                peer_id: 4002,
                grouped_id: None,
                text: "protected msg".into(),
                file_id: 8001,
                file_name: "secret.bin".into(),
                dc_id: 1,
            },
            MockMessageExtras {
                noforwards: true,
                ..Default::default()
            },
        )
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    // 1. Direct mode with thread = 0 -> ReplyTo omitted!
    let fwd_direct = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4001/10".to_string()],
                to: Some("destforum".to_string()),
                topic_id: Some(0),
                mode: ForwardMode::Direct,
                silent: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("direct forward");
    assert_eq!(fwd_direct.forwarded_count, 1);
    let recs = cluster.sent_records().await;
    assert_eq!(recs.len(), 1);
    assert!(!recs[0].has_reply_to, "thread=0 must omit ReplyTo");
    assert!(recs[0].silent);

    // 2. Direct mode with DROP_AUTHOR_FORBIDDEN falls back to Clone (existing media)
    cluster.clear_sent_records().await;
    cluster
        .faults
        .update(|f| f.drop_author_forbidden = true)
        .await;
    let fwd_drop = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4001/10".to_string()],
                to: Some("destforum".to_string()),
                topic_id: Some(42),
                mode: ForwardMode::Direct,
                drop_author: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("fallback on drop_author_forbidden");
    assert_eq!(fwd_drop.cloned_count, 1);
    let recs = cluster.sent_records().await;
    assert_eq!(recs.len(), 1);
    assert!(recs[0].existing_media);
    assert_eq!(recs[0].reply_to_msg_id, Some(42));
    assert_eq!(recs[0].reply_to_top_id, None);
    cluster
        .faults
        .update(|f| f.drop_author_forbidden = false)
        .await;

    // 3. --edit forces Clone mode with HTML entities
    cluster.clear_sent_records().await;
    let fwd_edit = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4001/10".to_string()],
                to: Some("destforum".to_string()),
                edit: Some("<i>edited open msg</i>".to_string()),
                mode: ForwardMode::Direct,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("edit clone");
    assert_eq!(fwd_edit.cloned_count, 1);
    let recs = cluster.sent_records().await;
    assert_eq!(recs[0].message.as_deref(), Some("edited open msg"));
    assert!(recs[0].has_entities);

    // 4. --dry-run performs zero RPC mutations and records planned route items (both direct and clone)
    cluster.clear_sent_records().await;
    let dry_direct = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4001/10".to_string()],
                to: Some("destforum".to_string()),
                topic_id: Some(5),
                mode: ForwardMode::Direct,
                silent: false,
                dry_run: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("dry run direct");
    assert_eq!(dry_direct.dry_run_count, 1);
    assert_eq!(dry_direct.dry_run_items.len(), 1);
    assert_eq!(dry_direct.dry_run_items[0].from_peer_id, 4001);
    assert_eq!(dry_direct.dry_run_items[0].message_ids, vec![10]);
    assert_eq!(dry_direct.dry_run_items[0].to_peer_id, 4003);
    assert_eq!(dry_direct.dry_run_items[0].to_peer_label, "destforum");
    assert_eq!(dry_direct.dry_run_items[0].topic_id, Some(5));
    assert_eq!(dry_direct.dry_run_items[0].mode, ForwardMode::Direct);
    assert!(!dry_direct.dry_run_items[0].silent);
    assert!(cluster.sent_records().await.is_empty());

    let dry = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4002/20".to_string()],
                to: Some("destforum".to_string()),
                topic_id: Some(5),
                silent: true,
                dry_run: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("dry run");
    assert_eq!(dry.dry_run_count, 1);
    assert_eq!(dry.dry_run_items.len(), 1);
    assert_eq!(dry.dry_run_items[0].from_peer_id, 4002);
    assert_eq!(dry.dry_run_items[0].message_ids, vec![20]);
    assert_eq!(dry.dry_run_items[0].to_peer_id, 4003);
    assert_eq!(dry.dry_run_items[0].to_peer_label, "destforum");
    assert_eq!(dry.dry_run_items[0].topic_id, Some(5));
    assert_eq!(dry.dry_run_items[0].mode, ForwardMode::Clone);
    assert!(dry.dry_run_items[0].silent);
    assert!(cluster.sent_records().await.is_empty());

    // 5. Protected clone failure propagates error AND cleans up staging dir (zero leak!)
    cluster
        .faults
        .update(|f| f.chat_write_forbidden = true)
        .await;
    let err = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4002/20".to_string()],
                to: Some("destforum".to_string()),
                mode: ForwardMode::Direct,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    assert!(matches!(err, Err(EngineError::PermissionDenied(_))));
    let staging_dir = tmp.path().join("state").join("staging");
    if staging_dir.exists() {
        let count = std::fs::read_dir(&staging_dir).expect("test").count();
        assert_eq!(count, 0, "staging directory must be empty after drop");
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn r2_regression_forward_clone_12_album_batches_and_staging_cleanup() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7001,
            access_hash: 700_111,
            title: "Open Album".into(),
            username: Some("openalb7001".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7002,
            access_hash: 700_222,
            title: "Protected Album".into(),
            username: Some("protalb7002".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: true,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7003,
            access_hash: 700_333,
            title: "Dest Album".into(),
            username: Some("destalb7003".into()),
            broadcast: false,
            megagroup: true,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    for i in 1..=12i32 {
        let payload = MockTelegramCluster::deterministic_bytes(4096, i as u8);
        cluster.seed_file(7100 + i64::from(i), payload).await;
        cluster
            .seed_message(MockMessageSpec {
                id: i,
                peer_id: 7001,
                grouped_id: Some(777_001),
                text: format!("open item {i}"),
                file_id: 7100 + i64::from(i),
                file_name: format!("open_{i}.bin"),
                dc_id: 1,
            })
            .await;
        cluster
            .seed_message_rich(
                MockMessageSpec {
                    id: i,
                    peer_id: 7002,
                    grouped_id: Some(777_002),
                    text: format!("prot item {i}"),
                    file_id: 7100 + i64::from(i),
                    file_name: format!("prot_{i}.bin"),
                    dc_id: 1,
                },
                MockMessageExtras {
                    noforwards: true,
                    ..Default::default()
                },
            )
            .await;
    }

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    // 1. Unprotected 12-item album in ForwardMode::Clone -> 2 SendMultiMedia calls (10 + 2)
    let res_open = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/7001/1".to_string()],
                to: Some("destalb7003".to_string()),
                mode: ForwardMode::Clone,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("clone 12-item open album");
    assert_eq!(res_open.cloned_count, 12);
    let recs = cluster.sent_records().await;
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].album_captions.len(), 10);
    assert_eq!(recs[1].album_captions.len(), 2);
    assert!(
        recs.iter()
            .flat_map(|r| &r.album_captions)
            .map(String::as_str)
            .eq((1..=12).map(|i| format!("open item {i}")))
    );
    assert!(recs.iter().all(|r| r.existing_media));

    // 2. Protected 12-item album in ForwardMode::Clone -> staged 10 + 2 and zero staging leak
    cluster.clear_sent_records().await;
    let res_prot = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/7002/1".to_string()],
                to: Some("destalb7003".to_string()),
                mode: ForwardMode::Clone,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("clone 12-item protected album");
    assert_eq!(res_prot.cloned_count, 12);
    let recs = cluster.sent_records().await;
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].album_captions.len(), 10);
    assert_eq!(recs[1].album_captions.len(), 2);
    assert!(
        recs.iter()
            .flat_map(|r| &r.album_captions)
            .map(String::as_str)
            .eq((1..=12).map(|i| format!("prot item {i}")))
    );
    assert!(recs.iter().all(|r| r.existing_media));

    let staging_dir = tmp.path().join("state").join("staging");
    if staging_dir.exists() {
        assert_eq!(std::fs::read_dir(&staging_dir).expect("read").count(), 0);
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_url_resolution_and_rejection_in_forward_up_and_chat() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 200_111,
            title: "Source Channel".into(),
            username: Some("srcchan".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2002,
            access_hash: 200_222,
            title: "Target Channel".into(),
            username: Some("targetchan".into()),
            broadcast: false,
            megagroup: true,
            forum: true,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 11,
                peer_id: 2001,
                grouped_id: None,
                text: "hello from source".into(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
            },
            MockMessageExtras::default(),
        )
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    // 1. Valid single-segment peer URLs and message-link targets in forward --to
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
        let res = engine
            .submit_forward(
                ForwardOptions {
                    from: vec!["https://t.me/c/2001/11".into()],
                    to: Some(target.to_string()),
                    mode: ForwardMode::Direct,
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .unwrap_or_else(|e| panic!("forward --to '{target}' should succeed: {e}"));
        assert_eq!(res.forwarded_count, 1);
        let fwd = cluster.sent_records().await;
        assert_eq!(fwd.len(), 1, "target '{target}'");
        assert_eq!(fwd[0].to_peer_id, Some(2002), "target '{target}'");
    }

    // 2. Peer URL with explicit --topic
    cluster.clear_sent_records().await;
    let route_res = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/2001/11".into()],
                to: Some("t.me/targetchan".into()),
                topic_id: Some(42),
                mode: ForwardMode::Direct,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("forward with peer URL and topic");
    assert_eq!(route_res.forwarded_count, 1);
    let fwd = cluster.sent_records().await;
    assert_eq!(fwd[0].to_peer_id, Some(2002));
    assert_eq!(fwd[0].reply_to_top_id, Some(42));

    // 3. Invalid targets MUST still fail with InvalidInput (CLI exit 2),
    //    and unknown numeric/username peer targets fail with NotFound (CLI exit 6).
    for invalid in [
        "1 + ",
        "@bad peer",
        "https://example.com/foo",
        "t.me/c/",
        "https://t.me/c/2002",
        "t.me/+invitehash",
    ] {
        let err = engine
            .submit_forward(
                ForwardOptions {
                    from: vec!["https://t.me/c/2001/11".into()],
                    to: Some(invalid.to_string()),
                    mode: ForwardMode::Direct,
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect_err("invalid forward target must fail");
        assert!(
            matches!(err, EngineError::InvalidInput(_)),
            "expected InvalidInput for '{invalid}', got {err:?}"
        );
    }
    for unknown_peer in ["12345", "nonexistent_peer_xyz"] {
        let err = engine
            .submit_forward(
                ForwardOptions {
                    from: vec!["https://t.me/c/2001/11".into()],
                    to: Some(unknown_peer.to_string()),
                    mode: ForwardMode::Direct,
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect_err("unknown forward peer must fail");
        assert!(
            matches!(err, EngineError::NotFound(_)),
            "expected NotFound for '{unknown_peer}', got {err:?}"
        );
    }

    // 4. Upload --chat + chat export/users with peer URLs
    let sample_file = tmp.path().join("sample.txt");
    std::fs::write(&sample_file, b"peer url upload").expect("write");
    let sample_file_2 = tmp.path().join("sample2.txt");
    std::fs::write(&sample_file_2, b"peer url upload via chat").expect("write");

    cluster.clear_sent_records().await;
    let up_chat_rel = engine
        .submit_upload(
            UploadOptions {
                paths: vec![sample_file],
                chat: Some("t.me/targetchan".into()),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("upload --chat t.me/targetchan");
    assert_eq!(up_chat_rel.uploaded.len(), 1);
    assert_eq!(cluster.sent_records().await[0].to_peer_id, Some(2002));

    cluster.clear_sent_records().await;
    let up_chat = engine
        .submit_upload(
            UploadOptions {
                paths: vec![sample_file_2],
                chat: Some("https://t.me/targetchan".into()),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("upload --chat https://t.me/targetchan");
    assert_eq!(up_chat.uploaded.len(), 1);
    assert_eq!(cluster.sent_records().await[0].to_peer_id, Some(2002));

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
        .seed_channel(MockChannelSpec {
            id: 8101,
            access_hash: 810_111,
            title: "Persisted Source".into(),
            username: Some("persistchan".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let payload = MockTelegramCluster::deterministic_bytes(512, 0x42);
    cluster.seed_file(9101, payload).await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 11,
                peer_id: 8101,
                grouped_id: None,
                text: "hello".into(),
                file_id: 9101,
                file_name: "persist.bin".into(),
                dc_id: 1,
            },
            MockMessageExtras::default(),
        )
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
        .load_session_rehydrated(&secrets, &tdl_core::Namespace::default())
        .await
        .expect("load session")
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
async fn canceling_a_clone_forward_mid_upload_leaves_no_resumable_upload() {
    let cluster = MockTelegramCluster::start().await;
    for (id, title, username, noforwards) in [
        (4101, "Protected", "protected4101", true),
        (4102, "Dest", "dest4102", false),
    ] {
        cluster
            .seed_channel(MockChannelSpec {
                id,
                access_hash: id * 100,
                title: title.into(),
                username: Some(username.into()),
                broadcast: true,
                megagroup: false,
                forum: false,
                noforwards,
                photo_id: None,
            })
            .await;
    }
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x43);
    cluster.seed_file(8101, payload).await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 1,
                peer_id: 4101,
                grouped_id: None,
                text: "protected".into(),
                file_id: 8101,
                file_name: "staged.bin".into(),
                dc_id: 1,
            },
            MockMessageExtras {
                noforwards: true,
                ..Default::default()
            },
        )
        .await;
    cluster
        .faults
        .update(|f| f.upload_delay = Some(Duration::from_millis(80)))
        .await;
    let app = AppConfig {
        threads: 1,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;

    let cancel = CancelToken::new();
    let mut rx = engine.subscribe();
    let stop = cancel.clone();
    let wait_for_upload = async move {
        while let Ok(ev) = rx.recv().await {
            if matches!(ev, EngineEvent::TransferProgress(ref p) if p.kind == TransferKind::Upload)
            {
                stop.cancel();
                return;
            }
        }
    };
    let (res, ()) = tokio::join!(
        engine.submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4101/1".to_string()],
                to: Some("dest4102".to_string()),
                mode: ForwardMode::Clone,
                ..Default::default()
            },
            cancel.clone(),
        ),
        wait_for_upload,
    );
    assert!(matches!(res, Err(EngineError::Canceled)), "got {res:?}");

    // The staged source is gone, so the upload must not be left resumable.
    let uploads = engine
        .storage()
        .list_tasks(None, None)
        .await
        .expect("list tasks")
        .into_iter()
        .filter(|t| t.kind == TransferKind::Upload)
        .collect::<Vec<_>>();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].state, TransferState::Canceled);
    let resume_state = engine
        .storage()
        .get_app_metadata(&format!("upload_state:{}", uploads[0].id))
        .await
        .expect("get_app_metadata");
    assert_eq!(resume_state, None);
    let staging_dir = tmp.path().join("state").join("staging");
    if staging_dir.exists() {
        assert_eq!(std::fs::read_dir(&staging_dir).expect("read").count(), 0);
    }

    // A clone whose part upload fails (not just is canceled) must also settle its staging
    // upload: the temp source is deleted, so the row must go terminal, not stay resumable.
    cluster
        .faults
        .update(|f| {
            f.upload_delay = None;
            f.generic_rules.push(GenericFaultRule {
                rpc_name: "upload.saveFilePart".into(),
                dc_id: None,
                file_id: None,
                participant_filter: None,
                action: GenericFaultAction::RpcError,
                remaining: None,
                code: 403,
                message: "CHAT_WRITE_FORBIDDEN".into(),
                stall_ms: 0,
                then_rules: Vec::new(),
            });
        })
        .await;
    engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4101/1".into()],
                to: Some("dest4102".into()),
                mode: ForwardMode::Clone,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("clone part upload failed");
    let failed = engine
        .storage()
        .list_tasks(None, None)
        .await
        .expect("tasks")
        .into_iter()
        .find(|t| t.kind == TransferKind::Upload && t.id != uploads[0].id)
        .expect("failed upload");
    assert_eq!(failed.state, TransferState::Canceled);
    assert!(
        engine
            .storage()
            .get_app_metadata(&format!("upload_state:{}", failed.id))
            .await
            .expect("metadata")
            .is_none()
    );

    // Same for a failed staging download: terminal row, failure preserved in history.
    cluster
        .faults
        .update(|f| {
            f.generic_rules.clear();
            f.generic_rules.push(GenericFaultRule {
                rpc_name: "upload.getFile".into(),
                dc_id: None,
                file_id: None,
                participant_filter: None,
                action: GenericFaultAction::RpcError,
                remaining: None,
                code: 500,
                message: "RPC_CALL_FAIL".into(),
                stall_ms: 0,
                then_rules: Vec::new(),
            });
        })
        .await;
    engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4101/1".into()],
                to: Some("dest4102".into()),
                mode: ForwardMode::Clone,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("clone staging download failed");
    let downloads = engine
        .storage()
        .list_tasks(None, None)
        .await
        .expect("tasks")
        .into_iter()
        .filter(|t| t.kind == TransferKind::Download)
        .collect::<Vec<_>>();
    assert!(
        !downloads.is_empty() && downloads.iter().all(|t| t.state.is_terminal()),
        "{downloads:?}"
    );
    let interrupted = downloads
        .iter()
        .find(|t| t.state == TransferState::Canceled)
        .expect("interrupted staging download");
    assert!(interrupted.last_error.is_some(), "{interrupted:?}");

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn clone_protected_document_album_sets_force_file() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 4201,
            access_hash: 420_101,
            title: "Protected Album Src".into(),
            username: Some("prot_album_src".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: true,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 4202,
            access_hash: 420_202,
            title: "Protected Album Dest".into(),
            username: Some("prot_album_dest".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_file(8201, MockTelegramCluster::deterministic_bytes(8192, 0xA1))
        .await;
    cluster
        .seed_file(8202, MockTelegramCluster::deterministic_bytes(8192, 0xA2))
        .await;
    for (msg_id, file_id, name) in [(1, 8201, "doc_a.png"), (2, 8202, "doc_b.pdf")] {
        cluster
            .seed_message_rich(
                MockMessageSpec {
                    id: msg_id,
                    peer_id: 4201,
                    grouped_id: Some(77_700),
                    text: if msg_id == 1 {
                        "album caption".into()
                    } else {
                        String::new()
                    },
                    file_id,
                    file_name: name.into(),
                    dc_id: 1,
                },
                MockMessageExtras {
                    noforwards: true,
                    ..Default::default()
                },
            )
            .await;
    }

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let res = engine
        .submit_forward(
            ForwardOptions {
                from: vec![
                    "https://t.me/c/4201/1".to_string(),
                    "https://t.me/c/4201/2".to_string(),
                ],
                to: Some("prot_album_dest".to_string()),
                mode: ForwardMode::Clone,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("staged clone of protected document album");
    assert_eq!(res.cloned_count, 2);

    let sent = cluster.sent_records().await;
    assert_eq!(sent.len(), 1, "album must be sent as one multi-media batch");
    assert_eq!(sent[0].msg_ids.len(), 2);
    assert!(
        sent[0].force_file,
        "staged document album must set force_file=true so Telegram does not reclassify documents"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn drop_captions_in_clone_mode_preserves_plain_text_and_strips_media_captions() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 4301,
            access_hash: 430_101,
            title: "Drop Cap Open Src".into(),
            username: Some("dropcap_open_src".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 4302,
            access_hash: 430_202,
            title: "Drop Cap Protected Src".into(),
            username: Some("dropcap_prot_src".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: true,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 4303,
            access_hash: 430_303,
            title: "Drop Cap Dest".into(),
            username: Some("dropcap_dest".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_file(8301, MockTelegramCluster::deterministic_bytes(4096, 0x55))
        .await;

    // Open source: 1 plain text message + 1 captioned media message.
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 1,
                peer_id: 4301,
                grouped_id: None,
                text: "plain text must survive".into(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
            },
            MockMessageExtras {
                has_media: false,
                ..Default::default()
            },
        )
        .await;
    cluster
        .seed_message(MockMessageSpec {
            id: 2,
            peer_id: 4301,
            grouped_id: None,
            text: "media caption must drop".into(),
            file_id: 8301,
            file_name: "clip.bin".into(),
            dc_id: 1,
        })
        .await;

    // Protected source: 1 plain text message + 1 captioned media message (exercises staged fallback).
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 1,
                peer_id: 4302,
                grouped_id: None,
                text: "protected plain text must survive".into(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
            },
            MockMessageExtras {
                has_media: false,
                noforwards: true,
                ..Default::default()
            },
        )
        .await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 2,
                peer_id: 4302,
                grouped_id: None,
                text: "protected media caption must drop".into(),
                file_id: 8301,
                file_name: "secret.bin".into(),
                dc_id: 1,
            },
            MockMessageExtras {
                noforwards: true,
                ..Default::default()
            },
        )
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    // 1. Explicit Clone mode with drop_captions=true.
    let res_clone = engine
        .submit_forward(
            ForwardOptions {
                from: vec![
                    "https://t.me/c/4301/1".to_string(),
                    "https://t.me/c/4301/2".to_string(),
                ],
                to: Some("dropcap_dest".to_string()),
                mode: ForwardMode::Clone,
                drop_captions: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("clone forward with drop_captions");
    assert_eq!(res_clone.cloned_count, 2);

    let sent = cluster.sent_records().await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].rpc_name, "messages.sendMessage");
    assert_eq!(sent[0].message.as_deref(), Some("plain text must survive"));
    assert_eq!(sent[1].rpc_name, "messages.sendMedia");
    assert_eq!(sent[1].message.as_deref(), Some(""));

    // 2. Direct mode falling back to Clone for protected channel with drop_captions=true.
    cluster.clear_sent_records().await;
    let res_fallback = engine
        .submit_forward(
            ForwardOptions {
                from: vec![
                    "https://t.me/c/4302/1".to_string(),
                    "https://t.me/c/4302/2".to_string(),
                ],
                to: Some("dropcap_dest".to_string()),
                mode: ForwardMode::Direct,
                drop_captions: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("protected fallback forward with drop_captions");
    assert_eq!(res_fallback.cloned_count, 2);

    let sent = cluster.sent_records().await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].rpc_name, "messages.sendMessage");
    assert_eq!(
        sent[0].message.as_deref(),
        Some("protected plain text must survive")
    );
    assert_eq!(sent[1].rpc_name, "messages.sendMedia");
    assert_eq!(sent[1].message.as_deref(), Some(""));

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn forward_edit_skips_empty_unsupported_messages_and_ignores_tag_only_html() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 4401,
            access_hash: 440_101,
            title: "Edit Edge Src".into(),
            username: Some("edit_edge_src".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 4402,
            access_hash: 440_202,
            title: "Edit Edge Dest".into(),
            username: Some("edit_edge_dest".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    // Message 1: empty/unsupported non-media message (e.g. poll/location/contact extracts to media=None, text="").
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 1,
                peer_id: 4401,
                grouped_id: None,
                text: String::new(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
            },
            MockMessageExtras {
                has_media: false,
                ..Default::default()
            },
        )
        .await;
    // Message 2: ordinary plain text message.
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 2,
                peer_id: 4401,
                grouped_id: None,
                text: "original text".into(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
            },
            MockMessageExtras {
                has_media: false,
                ..Default::default()
            },
        )
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    // 1a. `--dry-run` in Clone mode must match live clone and skip empty/unsupported messages.
    let dry_res = engine
        .submit_forward(
            ForwardOptions {
                from: vec![
                    "https://t.me/c/4401/1".to_string(),
                    "https://t.me/c/4401/2".to_string(),
                ],
                to: Some("edit_edge_dest".to_string()),
                edit: Some("<b>edited</b>".to_string()),
                dry_run: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("dry-run forward with --edit");
    assert_eq!(dry_res.dry_run_count, 1);
    assert_eq!(dry_res.dry_run_items.len(), 1);
    assert_eq!(dry_res.dry_run_items[0].message_ids, vec![2]);
    assert_eq!(dry_res.dry_run_items[0].mode, ForwardMode::Clone);

    let dry_only_empty = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4401/1".to_string()],
                to: Some("edit_edge_dest".to_string()),
                mode: ForwardMode::Clone,
                dry_run: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("dry-run clone of only empty message");
    assert_eq!(dry_only_empty.dry_run_count, 0);
    assert!(dry_only_empty.dry_run_items.is_empty());
    assert!(cluster.sent_records().await.is_empty());

    // 1b. `--edit` must NOT fabricate a text message for an empty/unsupported message.
    let res = engine
        .submit_forward(
            ForwardOptions {
                from: vec![
                    "https://t.me/c/4401/1".to_string(),
                    "https://t.me/c/4401/2".to_string(),
                ],
                to: Some("edit_edge_dest".to_string()),
                edit: Some("<b>edited</b>".to_string()),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("forward with --edit");
    assert_eq!(res.cloned_count, 1);
    let sent = cluster.sent_records().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].rpc_name, "messages.sendMessage");
    assert_eq!(sent[0].message.as_deref(), Some("edited"));

    // 2. Tag-only HTML `--edit "<b></b>"` in clone mode must not drop plain-text messages.
    cluster.clear_sent_records().await;
    let res_empty_tags = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4401/2".to_string()],
                to: Some("edit_edge_dest".to_string()),
                mode: ForwardMode::Clone,
                edit: Some("<b></b>".to_string()),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("clone forward with tag-only --edit");
    assert_eq!(res_empty_tags.cloned_count, 1);
    let sent = cluster.sent_records().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].rpc_name, "messages.sendMessage");
    assert_eq!(sent[0].message.as_deref(), Some("original text"));

    // 3. Whitespace-only HTML `--edit "<b>   </b>"` in direct mode stays Direct instead of forcing Clone.
    cluster.clear_sent_records().await;
    let res_ws_tags = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4401/2".to_string()],
                to: Some("edit_edge_dest".to_string()),
                mode: ForwardMode::Direct,
                edit: Some("<b>   </b>".to_string()),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("direct forward with whitespace-only HTML --edit");
    assert_eq!(res_ws_tags.forwarded_count, 1);
    assert_eq!(res_ws_tags.cloned_count, 0);
    let sent = cluster.sent_records().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].rpc_name, "messages.forwardMessages");

    // 4. Malformed HTML in `--edit` is still rejected.
    let err = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4401/2".to_string()],
                to: Some("edit_edge_dest".to_string()),
                edit: Some("<b>unclosed".to_string()),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("malformed HTML must still error");
    assert!(matches!(err, EngineError::InvalidInput(_)), "got {err:?}");

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
