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

mod clone_delivery;
mod peers;
