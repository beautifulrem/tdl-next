use super::*;

async fn protected_album_source() -> MockTelegramCluster {
    let cluster = MockTelegramCluster::start().await;
    for (id, title, username, noforwards) in [
        (4101, "Protected", "protected4101", true),
        (4102, "Dest", "dest4102", false),
    ] {
        cluster
            .seed_channel(MockChannelSpec {
                noforwards,
                ..MockChannelSpec::broadcast(id, id * 100, title, Some(username))
            })
            .await;
    }
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x43);
    cluster.seed_file(8101, payload).await;
    cluster
        .seed_message_rich(
            MockMessageSpec::new(4101, 1, "protected").with_file(8101, "staged.bin"),
            MockMessageExtras {
                noforwards: true,
                ..Default::default()
            },
        )
        .await;
    cluster
}

fn staged_clone() -> ForwardOptions {
    ForwardOptions {
        from: vec!["https://t.me/c/4101/1".into()],
        to: Some("dest4102".into()),
        mode: ForwardMode::Clone,
        ..Default::default()
    }
}

async fn fail_clone_rpc(cluster: &MockTelegramCluster, rpc: &str, code: i32, message: &str) {
    cluster
        .faults
        .update(|f| {
            f.generic_rules = vec![GenericFaultRule {
                code,
                message: message.into(),
                remaining: None,
                ..GenericFaultRule::new(rpc, GenericFaultAction::RpcError)
            }];
        })
        .await;
}

#[tokio::test]
async fn canceling_a_clone_forward_mid_upload_leaves_no_resumable_upload() {
    let cluster = protected_album_source().await;
    cluster
        .faults
        .update(|f| f.upload_delay = Some(Duration::from_millis(80)))
        .await;
    let (tmp, engine, backend) = setup_engine(&cluster, crate::common::single_worker()).await;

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
        engine.submit_forward(staged_clone(), cancel.clone(),),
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
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn failed_clone_publication_does_not_report_a_temporary_download() {
    let cluster = protected_album_source().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let token = engine
        .login_code_start("+15550001001")
        .await
        .expect("start login");
    engine
        .login_code_complete(&token, "12345")
        .await
        .expect("login");
    let mut opts = staged_clone();
    opts.dry_run = true;
    let preview = engine
        .submit_forward(opts.clone(), engine.cancel_token())
        .await
        .expect("preview");
    opts.dry_run = false;
    let db = engine.storage();
    let conn = rusqlite::Connection::open(db.db_path()).expect("open");
    conn.execute_batch(
        "CREATE TRIGGER reject_completion BEFORE UPDATE OF state ON tasks
         WHEN NEW.kind = 'download' AND NEW.state = 'completed'
         BEGIN SELECT RAISE(ABORT, 'cannot complete clone'); END;",
    )
    .expect("block completion");
    for plan in [None, Some(preview.plan.expect("clone plan"))] {
        opts.expected_plan = plan;
        let err = engine
            .submit_forward(opts.clone(), engine.cancel_token())
            .await
            .expect_err("completion failed");
        assert!(
            matches!(err, EngineError::Storage(ref message) if message.contains("cannot complete clone")),
            "{err:?}"
        );
        assert!(
            db.list_app_metadata_prefix("clone_staging:")
                .await
                .expect("journal")
                .is_empty()
        );
    }
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn failed_clone_journal_update_cleans_the_file_before_returning() {
    let cluster = protected_album_source().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let db = engine.storage();
    let conn = rusqlite::Connection::open(db.db_path()).expect("open");
    conn.execute_batch(
        "CREATE TRIGGER reject_identity BEFORE UPDATE ON app_metadata
         WHEN NEW.key GLOB 'clone_staging:*'
         BEGIN SELECT RAISE(ABORT, 'forced journal failure'); END;",
    )
    .expect("block the update after staging");
    let err = engine
        .submit_forward(staged_clone(), engine.cancel_token())
        .await
        .expect_err("recording the downloaded file failed");
    assert!(err.to_string().contains("forced journal failure"), "{err}");
    let root = engine.config().app.data_dir.join("staging");
    assert!(std::fs::read_dir(root).expect("staging").next().is_none());
    assert!(
        db.list_app_metadata_prefix("clone_staging:")
            .await
            .expect("journal")
            .is_empty()
    );
    let tasks = db.list_tasks(None, None).await.expect("tasks");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].kind, TransferKind::Download);
    assert_eq!(tasks[0].state, TransferState::Completed);
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn interrupted_clone_cleanup_preserves_the_record_until_reconciliation() {
    let cluster = protected_album_source().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    fail_clone_rpc(&cluster, "upload.saveFilePart", 403, "CHAT_WRITE_FORBIDDEN").await;
    let db = engine.storage();
    let conn = rusqlite::Connection::open(db.db_path()).expect("open");
    conn.execute_batch(
        "CREATE TRIGGER reject_cancel BEFORE UPDATE OF state ON tasks
        WHEN NEW.state = 'canceled' BEGIN SELECT RAISE(ABORT, 'forced cleanup failure'); END;",
    )
    .expect("block cleanup");
    let err = engine
        .submit_forward(staged_clone(), engine.cancel_token())
        .await
        .expect_err("upload failure");
    assert!(!err.to_string().contains("forced cleanup failure"), "{err}");
    let upload = db
        .list_tasks(None, None)
        .await
        .expect("tasks")
        .into_iter()
        .find(|t| t.kind == TransferKind::Upload)
        .expect("staging upload");
    assert_eq!(upload.state, TransferState::Failed);
    assert_eq!(
        db.list_app_metadata_prefix("clone_staging:")
            .await
            .expect("journal")
            .len(),
        1
    );
    conn.execute_batch("DROP TRIGGER reject_cancel")
        .expect("unblock cleanup");
    engine.reconcile_on_startup().await.expect("reconcile");
    assert_eq!(
        db.get_task(upload.id)
            .await
            .expect("task")
            .expect("upload")
            .state,
        TransferState::Canceled
    );
    assert!(
        db.list_app_metadata_prefix("clone_staging:")
            .await
            .expect("journal")
            .is_empty()
    );
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn failed_clone_transfers_are_terminal_and_keep_their_history() {
    let cluster = protected_album_source().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    fail_clone_rpc(&cluster, "upload.saveFilePart", 403, "CHAT_WRITE_FORBIDDEN").await;
    engine
        .submit_forward(staged_clone(), engine.cancel_token())
        .await
        .expect_err("clone part upload failed");
    let failed = engine
        .storage()
        .list_tasks(None, None)
        .await
        .expect("tasks")
        .into_iter()
        .find(|t| t.kind == TransferKind::Upload)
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

    fail_clone_rpc(&cluster, "upload.getFile", 500, "RPC_CALL_FAIL").await;
    engine
        .submit_forward(staged_clone(), engine.cancel_token())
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
            noforwards: true,
            ..MockChannelSpec::broadcast(
                4201,
                420_101,
                "Protected Album Src",
                Some("prot_album_src"),
            )
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            4202,
            420_202,
            "Protected Album Dest",
            Some("prot_album_dest"),
        ))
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
                    grouped_id: Some(77_700),
                    ..MockMessageSpec::new(
                        4201,
                        msg_id,
                        if msg_id == 1 { "album caption" } else { "" },
                    )
                    .with_file(file_id, name)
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
        .seed_channel(MockChannelSpec::broadcast(
            4301,
            430_101,
            "Drop Cap Open Src",
            Some("dropcap_open_src"),
        ))
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            noforwards: true,
            ..MockChannelSpec::broadcast(
                4302,
                430_202,
                "Drop Cap Protected Src",
                Some("dropcap_prot_src"),
            )
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            4303,
            430_303,
            "Drop Cap Dest",
            Some("dropcap_dest"),
        ))
        .await;
    cluster
        .seed_file(8301, MockTelegramCluster::deterministic_bytes(4096, 0x55))
        .await;

    // Open source: 1 plain text message + 1 captioned media message.
    cluster
        .seed_message_rich(
            MockMessageSpec::new(4301, 1, "plain text must survive"),
            MockMessageExtras {
                has_media: false,
                ..Default::default()
            },
        )
        .await;
    cluster
        .seed_message(
            MockMessageSpec::new(4301, 2, "media caption must drop").with_file(8301, "clip.bin"),
        )
        .await;

    // Protected source: 1 plain text message + 1 captioned media message (exercises staged fallback).
    cluster
        .seed_message_rich(
            MockMessageSpec::new(4302, 1, "protected plain text must survive"),
            MockMessageExtras {
                has_media: false,
                noforwards: true,
                ..Default::default()
            },
        )
        .await;
    cluster
        .seed_message_rich(
            MockMessageSpec::new(4302, 2, "protected media caption must drop")
                .with_file(8301, "secret.bin"),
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
