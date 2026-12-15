use super::*;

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
