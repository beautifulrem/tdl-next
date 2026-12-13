use std::fs::FileTimes;
use std::io::Write as _;
use std::time::{Duration, UNIX_EPOCH};

use crate::common::{minimal_jpeg_bytes, minimal_png_bytes, setup_engine, synthetic_mp4_bytes};
use tdl_core::AppConfig;
use tdl_engine::{
    CancelToken, ChatExportOptions, ChatExportType, EngineError, EngineEvent, ForwardMode,
    ForwardOptions, UploadOptions,
};
use tdl_protocol::{MtprotoBackend, PeerIdKind};
use tdl_testkit::{
    GenericFaultAction, GenericFaultRule, MockChannelSpec, MockMessageExtras, MockMessageSpec,
    MockTelegramCluster,
};

#[tokio::test]
async fn stopped_engine_cannot_forward_with_an_independent_token() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    engine.clone().shutdown().await.expect("shutdown");
    cluster.clear_audit_log().await;
    let result = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/testchannel/10".into()],
                mode: ForwardMode::Direct,
                ..Default::default()
            },
            CancelToken::new(),
        )
        .await;
    assert!(
        cluster.sent_records().await.is_empty(),
        "sent after shutdown"
    );
    assert!(matches!(result, Err(EngineError::Canceled)), "{result:?}");
    assert!(cluster.audit_log().await.is_empty());
    backend.shutdown().await;
}

#[tokio::test]
async fn shutdown_stops_a_forward_waiting_with_an_independent_token() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    cluster
        .faults
        .update(|f| f.next_forward_flood_waits = vec![(1, false)])
        .await;
    let mut events = engine.subscribe();
    let caller = CancelToken::new();
    let send = engine.submit_forward(
        ForwardOptions {
            from: vec!["https://t.me/testchannel/10".into()],
            mode: ForwardMode::Direct,
            ..Default::default()
        },
        caller.clone(),
    );
    tokio::pin!(send);
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            tokio::select! {
                ev = events.recv() => if matches!(ev.expect("event"), EngineEvent::RateLimitWait { .. }) {
                    break;
                },
                res = &mut send => panic!("forward did not wait: {res:?}"),
            }
        }
        engine.clone().shutdown().await.expect("shutdown");
        let result = send.await;
        assert!(cluster.sent_records().await.is_empty(), "retried after shutdown");
        assert!(matches!(result, Err(EngineError::Canceled)), "{result:?}");
        assert!(!caller.is_cancelled());
    }).await.expect("cancel the forward");
    backend.shutdown().await;
}

#[tokio::test]
async fn stopped_engine_cannot_remove_a_previously_delivered_source() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let path = tmp.path().join("delivered.bin");
    std::fs::write(&path, b"keep me").expect("source");
    let opts = |remove| UploadOptions {
        paths: vec![path.clone()],
        chat: Some("testchannel".into()),
        remove,
        ..Default::default()
    };
    let uploaded = engine
        .submit_upload(opts(false), CancelToken::new())
        .await
        .expect("deliver");
    assert_eq!(uploaded.uploaded.len(), 1);
    engine.clone().shutdown().await.expect("shutdown");
    let result = engine.submit_upload(opts(true), CancelToken::new()).await;
    assert!(path.exists(), "source removed after shutdown");
    assert_eq!(std::fs::read(path).expect("source"), b"keep me");
    assert!(matches!(result, Err(EngineError::Canceled)), "{result:?}");
    assert_eq!(cluster.sent_records().await.len(), 1);
    backend.shutdown().await;
}

#[tokio::test]
async fn up_photo_over_10mib_fails_fast_before_upload() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 3002,
            access_hash: 300_222,
            title: "Upload Target".into(),
            username: Some("upchan2".into()),
            broadcast: false,
            megagroup: true,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let big_png = tmp.path().join("big.png");
    let mut bytes = minimal_png_bytes();
    bytes.resize(10 * 1024 * 1024 + 1, 0);
    std::fs::write(&big_png, &bytes).expect("write");

    let err = engine
        .submit_upload(
            UploadOptions {
                paths: vec![big_png.clone()],
                chat: Some("upchan2".into()),
                photo: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("oversized photo must be rejected");
    match err {
        EngineError::InvalidInput(msg) => {
            assert!(msg.contains("10 MiB"), "message must name the limit: {msg}");
            assert!(
                msg.contains("--photo"),
                "message must suggest dropping --photo: {msg}"
            );
        }
        other => panic!("expected InvalidInput, got {other:?}"),
    }
    assert!(
        cluster.sent_records().await.is_empty(),
        "nothing may be uploaded or sent"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn up_resends_same_length_file_edited_within_a_second() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 3002,
            access_hash: 300_222,
            title: "Upload Target".into(),
            username: Some("upchan2".into()),
            broadcast: false,
            megagroup: true,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let path = tmp.path().join("same-second.bin");
    let write_at = |millis: u64, bytes: &[u8]| {
        let mut f = std::fs::File::create(&path).expect("create");
        f.write_all(bytes).expect("write");
        f.set_times(FileTimes::new().set_modified(
            UNIX_EPOCH + Duration::from_secs(1_700_000_000) + Duration::from_millis(millis),
        ))
        .expect("set times");
    };
    let modified = || {
        std::fs::metadata(&path)
            .expect("meta")
            .modified()
            .expect("mtime")
            .duration_since(UNIX_EPOCH)
            .expect("after epoch")
    };

    write_at(100, b"first");
    let first_mtime = modified();

    let opts = || UploadOptions {
        paths: vec![path.clone()],
        chat: Some("upchan2".into()),
        ..Default::default()
    };

    let first = engine
        .submit_upload(opts(), engine.cancel_token())
        .await
        .expect("first upload");
    assert_eq!(first.uploaded.len(), 1);

    // Same length and same mtime second: dedupe must look below second resolution.
    write_at(900, b"other");
    let second_mtime = modified();
    assert_eq!(first_mtime.as_secs(), second_mtime.as_secs());
    assert_ne!(first_mtime, second_mtime);

    let second = engine
        .submit_upload(opts(), engine.cancel_token())
        .await
        .expect("second upload");
    assert_eq!(second.uploaded.len(), 1);
    assert_eq!(second.skipped_idempotent, 0);

    let third = engine
        .submit_upload(opts(), engine.cancel_token())
        .await
        .expect("third upload");
    assert_eq!(third.skipped_idempotent, 1);
    assert_eq!(cluster.sent_records().await.len(), 2);

    // Same length AND same mtime but different bytes is a NEW upload: metadata alone must
    // neither skip the send nor authorize --rm to delete bytes that were never uploaded.
    write_at(900, b"third");
    assert_eq!(modified(), second_mtime);
    let with_rm = || UploadOptions {
        remove: true,
        ..opts()
    };
    let (plan, summary) = engine
        .preview_upload(with_rm(), engine.cancel_token())
        .await
        .expect("preview edit");
    assert_eq!(plan.len(), 1);
    assert_eq!(summary.skipped_idempotent, 0);
    assert_eq!(std::fs::read(&path).expect("not removed"), b"third");

    let fourth = engine
        .submit_upload(with_rm(), engine.cancel_token())
        .await
        .expect("resend edit");
    assert_eq!(fourth.uploaded.len(), 1);
    assert_eq!(cluster.sent_records().await.len(), 3);
    assert_eq!(fourth.removed_files, vec![path.clone()]);
    assert!(!path.exists());

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn partial_album_receipt_never_removes_files_or_resends_automatically() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let paths = [tmp.path().join("a.mp4"), tmp.path().join("b.mp4")];
    for path in &paths {
        std::fs::write(path, synthetic_mp4_bytes(1280, 720, 1000, 4000)).expect("video");
        std::fs::write(path.with_extension("thumb"), minimal_jpeg_bytes()).expect("thumb");
    }
    let opts = UploadOptions {
        paths: paths.to_vec(),
        chat: Some("testchannel".into()),
        group: true,
        remove: true,
        ..Default::default()
    };
    cluster
        .faults
        .update(|f| f.next_receipt_len = Some(1))
        .await;
    for _ in 0..2 {
        let result = engine
            .submit_upload(opts.clone(), engine.cancel_token())
            .await;
        assert!(
            matches!(&result, Err(EngineError::InvalidResponse(_))),
            "{result:?}"
        );
        assert_eq!(cluster.sent_records().await.len(), 1);
        for path in &paths {
            assert!(path.exists() && path.with_extension("thumb").exists());
        }
    }
    let records = engine
        .storage()
        .list_app_metadata_prefix("upload_idem:")
        .await
        .expect("receipts");
    assert_eq!(records.len(), 1);
    let mut record: serde_json::Value = serde_json::from_str(&records[0].1).expect("receipt");
    assert_eq!(record["completed"], false);
    // Older versions could save an incomplete response as completed.
    record["completed"] = true.into();
    engine
        .storage()
        .save_app_metadata(&records[0].0, &record.to_string(), 101)
        .await
        .expect("legacy receipt");
    assert!(matches!(
        engine
            .preview_upload(opts.clone(), engine.cancel_token())
            .await,
        Err(EngineError::InvalidResponse(_))
    ));
    assert!(matches!(
        engine
            .submit_upload(opts.clone(), engine.cancel_token())
            .await,
        Err(EngineError::InvalidResponse(_))
    ));
    assert_eq!(cluster.sent_records().await.len(), 1);
    let retry = engine
        .submit_upload(
            UploadOptions {
                restart: true,
                ..opts
            },
            engine.cancel_token(),
        )
        .await
        .expect("explicit restart");
    assert_eq!(retry.uploaded.len(), 2);
    assert_eq!(cluster.sent_records().await.len(), 2);
    for path in &paths {
        assert!(!path.exists() && !path.with_extension("thumb").exists());
    }
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn empty_forward_receipt_is_not_a_success() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    cluster
        .faults
        .update(|f| f.next_receipt_len = Some(0))
        .await;
    let result = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/2001/10".to_string()],
                to: Some("testchannel".into()),
                mode: ForwardMode::Direct,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    assert!(
        matches!(&result, Err(EngineError::InvalidResponse(_))),
        "{result:?}"
    );
    assert_eq!(cluster.sent_records().await.len(), 1);
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn up_concurrent_identical_submissions_send_once() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 3002,
            access_hash: 300_222,
            title: "Upload Target".into(),
            username: Some("upchan2".into()),
            broadcast: false,
            megagroup: true,
            forum: true,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let path = tmp.path().join("concurrent.bin");
    std::fs::write(&path, b"payload").expect("write");
    let opts = |topic_id| UploadOptions {
        paths: vec![path.clone()],
        chat: Some("upchan2".into()),
        topic_id,
        ..Default::default()
    };

    let (first, second, general) = tokio::join!(
        engine.submit_upload(opts(None), engine.cancel_token()),
        engine.submit_upload(opts(None), engine.cancel_token()),
        engine.submit_upload(opts(Some(1)), engine.cancel_token())
    );
    let first = first.expect("first upload");
    let second = second.expect("second upload");
    let general = general.expect("explicit General upload");
    assert_eq!(
        first.uploaded.len() + second.uploaded.len() + general.uploaded.len(),
        1
    );
    assert_eq!(
        first.skipped_idempotent + second.skipped_idempotent + general.skipped_idempotent,
        2
    );
    assert_eq!(cluster.sent_records().await.len(), 1);
    let state = engine
        .storage()
        .db_path()
        .parent()
        .expect("state directory");
    assert!(!std::fs::read_dir(state).expect("list state").any(|entry| {
        let name = entry.expect("entry").file_name();
        let name = name.to_string_lossy();
        name.starts_with("tdln.upload.") && name.ends_with(".lock")
    }));

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn up_thumb_mp4_group_11_album_idempotency_and_post_confirm_rm() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 3001,
            access_hash: 300_111,
            title: "Upload Target".into(),
            username: Some("upchan".into()),
            broadcast: false,
            megagroup: true,
            forum: true,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let src_dir = tmp.path().join("up_src");
    std::fs::create_dir_all(&src_dir).expect("mkdir");

    // 1. Flag validation
    assert!(matches!(
        engine
            .submit_upload(
                UploadOptions {
                    paths: vec![src_dir.clone()],
                    topic_id: Some(5),
                    chat: None,
                    ..Default::default()
                },
                engine.cancel_token()
            )
            .await,
        Err(EngineError::InvalidInput(_))
    ));

    // 2. Non-image .thumb MUST fail explicitly without sending media
    let clip_path = src_dir.join("clip.mp4");
    let thumb_path = src_dir.join("clip.thumb");
    std::fs::write(&clip_path, synthetic_mp4_bytes(1280, 720, 1000, 4000)).expect("test");
    std::fs::write(&thumb_path, b"not an image at all").expect("test");
    let bad_thumb_err = engine
        .submit_upload(
            UploadOptions {
                paths: vec![clip_path.clone()],
                chat: Some("upchan".into()),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    assert!(matches!(bad_thumb_err, Err(EngineError::InvalidInput(_))));
    assert!(cluster.sent_records().await.is_empty());

    // 3. Valid JPEG .thumb + MP4 metadata + --rm preserves on sendMedia failure!
    std::fs::write(&thumb_path, minimal_jpeg_bytes()).expect("test");
    cluster
        .faults
        .update(|f| f.chat_write_forbidden = true)
        .await;
    let rm_fail = engine
        .submit_upload(
            UploadOptions {
                paths: vec![clip_path.clone()],
                chat: Some("upchan".into()),
                topic_id: Some(7),
                remove: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    assert!(matches!(rm_fail, Err(EngineError::PermissionDenied(_))));
    assert!(clip_path.exists(), "must preserve media on send failure");
    assert!(thumb_path.exists(), "must preserve .thumb on send failure");

    // 4. Clear fault -> upload succeeds, MP4 metadata + thumb sent, BOTH files deleted post-confirm!
    cluster
        .faults
        .update(|f| f.chat_write_forbidden = false)
        .await;
    let up_ok = engine
        .submit_upload(
            UploadOptions {
                paths: vec![clip_path.clone()],
                chat: Some("upchan".into()),
                topic_id: Some(7),
                caption: Some("<b>clip</b> - video/mp4".into()),
                remove: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("upload ok");
    assert_eq!(up_ok.uploaded.len(), 1);
    assert!(!clip_path.exists(), "source must be deleted post-confirm");
    assert!(!thumb_path.exists(), ".thumb must be deleted post-confirm");

    let recs = cluster.sent_records().await;
    assert_eq!(recs.len(), 1);
    assert!(recs[0].has_thumb);
    assert!(recs[0].has_video_meta);
    assert!(recs[0].has_entities);
    assert_eq!(recs[0].reply_to_msg_id, Some(7));
    assert_eq!(recs[0].reply_to_top_id, None);
    assert_eq!(recs[0].message.as_deref(), Some("clip - video/mp4"));

    // 5. 11-item --group --photo splits into 10 + 1, clears captions on [1..], and tests idempotency
    cluster.clear_sent_records().await;
    let album_dir = tmp.path().join("album11");
    std::fs::create_dir_all(&album_dir).expect("test");
    for i in 1..=11 {
        std::fs::write(
            album_dir.join(format!("img_{i:02}.png")),
            minimal_png_bytes(),
        )
        .expect("test");
    }
    let alb_res = engine
        .submit_upload(
            UploadOptions {
                paths: vec![album_dir.clone()],
                chat: Some("upchan".into()),
                caption: Some("album caption".into()),
                photo: true,
                group: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("11-item album");
    assert_eq!(alb_res.uploaded.len(), 11);
    let recs = cluster.sent_records().await;
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].album_captions.len(), 10);
    assert_eq!(recs[0].album_captions[0], "album caption");
    assert!(recs[0].album_captions[1..].iter().all(|c| c.is_empty()));
    assert_eq!(recs[1].message.as_deref(), Some("album caption"));

    // Repeat without restart -> skipped_idempotent == 11
    let idem_res = engine
        .submit_upload(
            UploadOptions {
                paths: vec![album_dir],
                chat: Some("upchan".into()),
                caption: Some("album caption".into()),
                photo: true,
                group: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("idempotent skip");
    assert_eq!(idem_res.skipped_idempotent, 11);
    assert_eq!(cluster.sent_records().await.len(), 2);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn r2_regression_up_shared_thumb_refcount_remove_and_preserve_on_batch2_failure() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7401,
            access_hash: 740_111,
            title: "Up OK".into(),
            username: Some("upok7401".into()),
            broadcast: false,
            megagroup: true,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7402,
            access_hash: 740_222,
            title: "Up Fail".into(),
            username: Some("upfail7402".into()),
            broadcast: false,
            megagroup: true,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    // Case 1: a.bin (batch 1) + a.mp4 (batch 2) share a.thumb with remove=true.
    // Batch 1 succeeds, batch 2 fails via FIFO fault -> a.bin is deleted, a.mp4 AND a.thumb MUST be preserved!
    let dir1 = tmp.path().join("shared_fail");
    std::fs::create_dir_all(&dir1).expect("mkdir");
    let a_bin = dir1.join("a.bin");
    let a_mp4 = dir1.join("a.mp4");
    let a_thumb = dir1.join("a.thumb");
    std::fs::write(&a_bin, b"binary payload").expect("write bin");
    std::fs::write(&a_mp4, synthetic_mp4_bytes(640, 360, 1000, 2000)).expect("write mp4");
    std::fs::write(&a_thumb, minimal_jpeg_bytes()).expect("write thumb");

    cluster
        .faults
        .update(|f| {
            f.generic_rules.push(GenericFaultRule {
                rpc_name: "messages.sendMedia".to_string(),
                dc_id: None,
                file_id: None,
                participant_filter: None,
                action: GenericFaultAction::Pass,
                remaining: Some(1),
                code: 0,
                message: String::new(),
                stall_ms: 0,
                then_rules: Vec::new(),
            });
            f.generic_rules.push(GenericFaultRule {
                rpc_name: "messages.sendMedia".to_string(),
                dc_id: None,
                file_id: None,
                participant_filter: None,
                action: GenericFaultAction::RpcError,
                remaining: Some(1),
                code: 403,
                message: "CHAT_WRITE_FORBIDDEN".to_string(),
                stall_ms: 0,
                then_rules: Vec::new(),
            });
        })
        .await;

    let fail_res = engine
        .submit_upload(
            UploadOptions {
                paths: vec![dir1.clone()],
                chat: Some("upok7401".to_string()),
                remove: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    assert!(
        matches!(fail_res, Err(EngineError::PermissionDenied(_))),
        "batch 2 should fail with PermissionDenied, got {fail_res:?}"
    );
    assert!(!a_bin.exists(), "confirmed batch 1 source a.bin removed");
    assert!(a_mp4.exists(), "failed batch 2 source a.mp4 preserved");
    assert!(
        a_thumb.exists(),
        "shared a.thumb MUST be preserved when batch 2 fails"
    );

    // Retry without --restart (FIFO rules already consumed): batch 2 uploads a.mp4+a.thumb and deletes both!
    let retry_ok = engine
        .submit_upload(
            UploadOptions {
                paths: vec![dir1.clone()],
                chat: Some("upok7401".to_string()),
                remove: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("retry succeeds");
    assert_eq!(retry_ok.skipped_idempotent, 0);
    assert_eq!(retry_ok.uploaded.len(), 1);
    assert!(!a_mp4.exists());
    assert!(!a_thumb.exists());

    // Case 2: Clean two-batch run sharing b.thumb (b.bin + b.mp4) with remove=true succeeds and deletes b.thumb after batch 2!
    cluster.clear_sent_records().await;
    let dir2 = tmp.path().join("shared_ok");
    std::fs::create_dir_all(&dir2).expect("mkdir");
    let b_bin = dir2.join("b.bin");
    let b_mp4 = dir2.join("b.mp4");
    let b_thumb = dir2.join("b.thumb");
    std::fs::write(&b_bin, b"binary payload 2").expect("write bin");
    std::fs::write(&b_mp4, synthetic_mp4_bytes(640, 360, 1000, 2000)).expect("write mp4");
    std::fs::write(&b_thumb, minimal_jpeg_bytes()).expect("write thumb");

    let (preview_items, preview_summary) = engine
        .preview_upload(
            UploadOptions {
                paths: vec![dir2.clone()],
                chat: Some("upok7401".to_string()),
                remove: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("preview ok");
    assert_eq!(preview_items.len(), 2);
    assert_eq!(
        preview_summary
            .would_remove_files
            .iter()
            .filter(|p| p.extension().is_some_and(|e| e == "thumb"))
            .count(),
        1,
        "shared .thumb must appear exactly once in preview removals"
    );
    assert!(
        b_bin.exists() && b_mp4.exists() && b_thumb.exists(),
        "preview must not remove sources"
    );

    let ok_res = engine
        .submit_upload(
            UploadOptions {
                paths: vec![dir2],
                chat: Some("upok7401".to_string()),
                remove: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("both batches sharing thumb succeed");
    assert_eq!(ok_res.uploaded.len(), 2);
    assert!(!b_bin.exists());
    assert!(!b_mp4.exists());
    assert!(!b_thumb.exists());
    let recs = cluster.sent_records().await;
    assert_eq!(recs.len(), 2);
    assert!(recs[0].has_thumb && recs[1].has_thumb);

    // Case 3: export_chat with --thread when broadcast channel is not in list_dialogs()
    cluster
        .seed_channel(MockChannelSpec {
            id: 7501,
            access_hash: 750_111,
            title: "Unjoined Broadcast".into(),
            username: Some("unjoined7501".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7502,
            access_hash: 750_222,
            title: "Linked Discuss".into(),
            username: Some("linked7502".into()),
            broadcast: false,
            megagroup: true,
            forum: true,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster.set_channel_linked_chat(7501, 7502).await;
    cluster.seed_blocked_peer(3, 7501).await; // omitted from list_dialogs()
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 5,
                peer_id: 7502,
                grouped_id: None,
                text: "reply".into(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
            },
            MockMessageExtras {
                has_media: false,
                reply_to_top_id: Some(77),
                ..Default::default()
            },
        )
        .await;
    let exp_unjoined = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("7501".into()),
                export_type: ChatExportType::Last { count: 5 },
                thread: Some(77),
                all: true,
                output: tmp.path().join("unjoined_topic.json"),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("export unjoined broadcast topic");
    assert_eq!(exp_unjoined.chat_id, 7502);
    assert_eq!(exp_unjoined.exported_count, 1);

    // Case 4: export_chat with --thread on an unjoined megagroup that has a back-link
    // to a broadcast channel MUST keep json_chat_id == megagroup_id (not overwrite with broadcast).
    cluster
        .seed_unjoined_channel(MockChannelSpec {
            id: 7503,
            access_hash: 750_333,
            title: "Unjoined Megagroup".into(),
            username: Some("unjoinedmg7503".into()),
            broadcast: false,
            megagroup: true,
            forum: true,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster.set_channel_linked_chat(7503, 7501).await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 9,
                peer_id: 7503,
                grouped_id: None,
                text: "mg topic reply".into(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
            },
            MockMessageExtras {
                has_media: false,
                reply_to_top_id: Some(88),
                ..Default::default()
            },
        )
        .await;

    let mg_linked = backend
        .get_linked_chat(&tdl_protocol::PeerRefData {
            id: 7503,
            kind: PeerIdKind::Channel,
            access_hash: Some(750_333),
        })
        .await
        .expect("get_linked_chat");
    assert!(
        mg_linked.is_none(),
        "megagroup back-link must not be treated as discussion group"
    );

    let exp_unjoined_mg = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("unjoinedmg7503".into()),
                export_type: ChatExportType::Last { count: 5 },
                thread: Some(88),
                all: true,
                output: tmp.path().join("unjoined_mg_topic.json"),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("export unjoined megagroup topic");
    assert_eq!(exp_unjoined_mg.chat_id, 7503);
    assert_eq!(exp_unjoined_mg.exported_count, 1);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn forward_and_upload_retry_on_flood_wait_and_bound_persistent_flood() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 4101,
            access_hash: 410_111,
            title: "Flood Src".into(),
            username: Some("floodsrc".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 4102,
            access_hash: 410_222,
            title: "Flood Dst".into(),
            username: Some("flooddst".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let payload = MockTelegramCluster::deterministic_bytes(4096, 0x55);
    cluster.seed_file(9101, payload).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 11,
            peer_id: 4101,
            grouped_id: None,
            text: "flood test msg".into(),
            file_id: 9101,
            file_name: "flood.bin".into(),
            dc_id: 1,
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mut rx = engine.subscribe();

    // 1. Transient FLOOD_WAIT_1 on forward_messages recovers and emits RateLimitWait
    cluster
        .faults
        .update(|f| f.next_forward_flood_waits = vec![(1, false)])
        .await;
    let fwd_res = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4101/11".to_string()],
                to: Some("flooddst".to_string()),
                mode: ForwardMode::Direct,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("transient flood_wait on forward must recover");
    assert_eq!(fwd_res.forwarded_count, 1);

    let mut saw_rate_limit_event = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, EngineEvent::RateLimitWait { .. }) {
            saw_rate_limit_event = true;
        }
    }
    assert!(
        saw_rate_limit_event,
        "expected EngineEvent::RateLimitWait on forward FloodWait"
    );

    // 2. Transient FLOOD_WAIT_1 followed by DROP_AUTHOR_FORBIDDEN still falls back to Clone
    cluster.clear_sent_records().await;
    cluster
        .faults
        .update(|f| {
            f.next_forward_flood_waits = vec![(1, false)];
            f.drop_author_forbidden = true;
        })
        .await;
    let fallback_res = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4101/11".to_string()],
                to: Some("flooddst".to_string()),
                mode: ForwardMode::Direct,
                drop_author: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("flood_wait + drop_author_forbidden must fall back to clone");
    assert_eq!(fallback_res.cloned_count, 1);
    cluster
        .faults
        .update(|f| f.drop_author_forbidden = false)
        .await;

    // 3. Transient FLOOD_WAIT_1 on upload send_media recovers cleanly
    let up_file = tmp.path().join("flood_upload.txt");
    std::fs::write(&up_file, b"upload after flood wait").expect("write upload file");
    cluster
        .faults
        .update(|f| f.next_send_media_flood_waits = vec![(1, false)])
        .await;
    let up_res = engine
        .submit_upload(
            UploadOptions {
                paths: vec![up_file],
                chat: Some("flooddst".to_string()),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("transient flood_wait on upload send_media must recover");
    assert_eq!(up_res.uploaded.len(), 1);

    // 4. Persistent FloodWait exceeding max_chunk_retries.max(3) aborts with EngineError::RateLimited
    let max_retries = engine.config().max_chunk_retries.max(3) as usize;
    cluster
        .faults
        .update(|f| f.next_forward_flood_waits = vec![(1, false); max_retries + 1])
        .await;
    let err = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/c/4101/11".to_string()],
                to: Some("flooddst".to_string()),
                mode: ForwardMode::Direct,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("persistent flood_wait must fail once retry bound is exceeded");
    assert!(
        matches!(
            err,
            EngineError::RateLimited {
                seconds: 1,
                premium: false
            }
        ),
        "expected RateLimited, got {err:?}"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn later_upload_does_not_erase_an_unresolved_removal_journal() {
    use sha2::{Digest as _, Sha256};
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let dir = tmp.path().canonicalize().expect("canonical base");
    let source = dir.join("same.bin");
    let quarantine = dir.join(".tdln-rm-0123456789abcdef0123456789abcdef.tmp");
    std::fs::write(&source, b"new bytes").expect("new source");
    std::fs::write(&quarantine, b"needs recovery").expect("changed quarantine");
    let digest = Sha256::digest(source.as_os_str().as_encoded_bytes());
    let key = format!(
        "upload_rm_recovery:{}",
        tdl_protocol::encode_hex_lower(&digest)
    );
    let old = serde_json::json!({
        "source": tdl_storage::encode_path(&source),
        "quarantine": tdl_storage::encode_path(&quarantine),
        "identity": {"os": null, "size": 4, "mtime_secs": 1, "mtime_subsec_nanos": 0}
    })
    .to_string();
    engine
        .storage()
        .save_app_metadata(&key, &old, 1)
        .await
        .expect("seed journal");
    engine
        .submit_upload(
            UploadOptions {
                paths: vec![source.clone()],
                remove: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("send new file");
    assert_eq!(
        engine
            .storage()
            .get_app_metadata(&key)
            .await
            .expect("journal"),
        Some(old)
    );
    assert_eq!(
        std::fs::read(quarantine).expect("unresolved bytes"),
        b"needs recovery"
    );
    assert!(!source.exists());
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn up_continues_when_a_removal_journal_needs_manual_recovery() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let source = tmp.path().join("journal-test.bin");
    std::fs::write(&source, b"payload").expect("write source");
    engine
        .storage()
        .save_app_metadata("upload_rm_recovery:broken", "{", 1)
        .await
        .expect("seed broken journal");

    let summary = engine
        .submit_upload(
            UploadOptions {
                paths: vec![source],
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("upload must continue past an unrelated broken journal");
    assert_eq!(summary.uploaded.len(), 1);
    assert!(
        engine
            .storage()
            .get_app_metadata("upload_rm_recovery:broken")
            .await
            .expect("journal")
            .is_some()
    );
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn up_remove_keeps_a_shared_thumb_until_a_batch_of_this_run_sends_it() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7601,
            access_hash: 760_111,
            title: "Up Skip".into(),
            username: Some("upskip7601".into()),
            broadcast: false,
            megagroup: true,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let upload = |dir: std::path::PathBuf, remove: bool| {
        engine.submit_upload(
            UploadOptions {
                paths: vec![dir],
                chat: Some("upskip7601".to_string()),
                remove,
                ..Default::default()
            },
            engine.cancel_token(),
        )
    };

    // Every batch was sent by an earlier run: the shared thumb outlives them all.
    let all_sent = tmp.path().join("all_sent");
    std::fs::create_dir_all(&all_sent).expect("mkdir");
    let (c_bin, c_mp4, c_thumb) = (
        all_sent.join("c.bin"),
        all_sent.join("c.mp4"),
        all_sent.join("c.thumb"),
    );
    std::fs::write(&c_bin, b"binary payload").expect("write bin");
    std::fs::write(&c_mp4, synthetic_mp4_bytes(640, 360, 1000, 2000)).expect("write mp4");
    std::fs::write(&c_thumb, minimal_jpeg_bytes()).expect("write thumb");
    let first = upload(all_sent.clone(), false).await.expect("first run");
    assert_eq!(first.uploaded.len(), 2);
    let skipped = upload(all_sent, true).await.expect("skipping run");
    assert_eq!(skipped.skipped_idempotent, 2);
    assert!(skipped.uploaded.is_empty());
    let mut skipped_removed = skipped.removed_files;
    skipped_removed.sort();
    let mut expected_removed = vec![c_bin.clone(), c_mp4.clone()];
    expected_removed.sort();
    assert_eq!(skipped_removed, expected_removed);
    assert!(!c_bin.exists() && !c_mp4.exists());
    assert!(c_thumb.exists(), "no batch of this run sent the thumb");

    // The batch sent now comes first and the skipped one last: the skip releases the thumb.
    let one_sent = tmp.path().join("one_sent");
    std::fs::create_dir_all(&one_sent).expect("mkdir");
    let (d_bin, d_mp4, d_thumb) = (
        one_sent.join("d.bin"),
        one_sent.join("d.mp4"),
        one_sent.join("d.thumb"),
    );
    std::fs::write(&d_mp4, synthetic_mp4_bytes(640, 360, 1000, 2000)).expect("write mp4");
    std::fs::write(&d_thumb, minimal_jpeg_bytes()).expect("write thumb");
    let first = upload(one_sent.clone(), false).await.expect("first run");
    assert_eq!(first.uploaded.len(), 1);
    std::fs::write(&d_bin, b"binary payload").expect("write bin");
    let mixed = upload(one_sent, true).await.expect("mixed run");
    assert_eq!(mixed.skipped_idempotent, 1);
    assert_eq!(mixed.uploaded.len(), 1);
    assert_eq!(mixed.uploaded[0].source_path, d_bin);
    assert!(!d_bin.exists(), "the sent source is removed");
    assert!(!d_mp4.exists(), "the skipped source is removed on retry");
    assert!(
        !d_thumb.exists(),
        "the last batch using the thumb released it"
    );
    let mut mixed_removed = mixed.removed_files;
    mixed_removed.sort();
    let mut expected_removed = vec![d_bin, d_mp4, d_thumb];
    expected_removed.sort();
    assert_eq!(mixed_removed, expected_removed);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn upload_retries_on_peer_slowmode_wait_and_emits_rate_limit_event() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mut rx = engine.subscribe();

    cluster
        .faults
        .update(|f| f.next_slowmode_wait = Some(1))
        .await;
    let payload = tmp.path().join("slowmode.bin");
    std::fs::write(&payload, b"slowmode payload").expect("write");

    let res = engine
        .submit_upload(
            UploadOptions {
                paths: vec![payload],
                chat: Some("testchannel".into()),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("upload should wait out slowmode and succeed");
    assert_eq!(res.uploaded.len(), 1);
    assert_eq!(cluster.sent_records().await.len(), 1);

    let mut saw_slowmode = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            tdl_engine::EngineEvent::RateLimitWait {
                kind: tdl_engine::RateLimitKind::SlowmodeWait,
                peer_id: Some(_),
                ..
            }
        ) {
            saw_slowmode = true;
            break;
        }
    }
    assert!(
        saw_slowmode,
        "expected RateLimitWait(SlowmodeWait) event with target peer_id"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn upload_finds_full_name_thumbnail_inside_non_utf8_directory() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let album = tmp.path().join(OsStr::from_bytes(b"album-\xff"));
    std::fs::create_dir(&album).expect("create album directory");
    let clip = album.join("clip.mp4");
    let thumb = album.join("clip.mp4.thumb");
    std::fs::write(&clip, synthetic_mp4_bytes(1280, 720, 1000, 4000)).expect("write video");
    std::fs::write(&thumb, minimal_jpeg_bytes()).expect("write thumbnail");
    let result = engine
        .submit_upload(
            UploadOptions {
                paths: vec![clip],
                chat: Some("testchannel".into()),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("upload");
    assert_eq!(result.uploaded.len(), 1);
    assert_eq!(
        result.uploaded[0].thumb_path.as_deref(),
        Some(thumb.as_path())
    );
    assert!(cluster.sent_records().await[0].has_thumb);
    engine.shutdown().await.expect("shutdown engine");
    backend.shutdown().await;
}

#[tokio::test]
async fn upload_resumes_chunk_progress_across_equivalent_path_spellings() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let app = AppConfig {
        threads: 1,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;
    let sub = tmp.path().join("sub");
    std::fs::create_dir_all(&sub).expect("mkdir sub");

    // 6 parts at 512 KiB = 3 MiB with 80ms per-part delay so cancelling after the first
    // reported part reliably leaves partial chunk progress even on slow CI runners.
    let direct_path = tmp.path().join("resume_clip.bin");
    let thumb_path = tmp.path().join("resume_clip.thumb");
    std::fs::write(&direct_path, vec![0x5Au8; 3 * 1024 * 1024]).expect("write clip");
    std::fs::write(&thumb_path, minimal_jpeg_bytes()).expect("write thumb");

    cluster
        .faults
        .update(|f| f.upload_delay = Some(Duration::from_millis(80)))
        .await;

    let cancel = tdl_engine::CancelToken::new();
    let mut rx = engine.subscribe();
    let stop = cancel.clone();
    let cancel_after_first_part = async move {
        while let Ok(ev) = rx.recv().await {
            if let EngineEvent::TransferProgress(p) = ev
                && p.kind == tdl_core::TransferKind::Upload
                && p.bytes_done > 0
            {
                stop.cancel();
                return;
            }
        }
    };
    let (first_res, ()) = tokio::join!(
        engine.submit_upload(
            UploadOptions {
                paths: vec![direct_path.clone()],
                chat: Some("testchannel".into()),
                ..Default::default()
            },
            cancel,
        ),
        cancel_after_first_part,
    );
    assert!(
        matches!(first_res, Err(EngineError::Canceled)),
        "expected Canceled on mid-upload cancel, got {first_res:?}"
    );

    let uploaded_before = cluster.state_snapshot().await.uploaded_parts;
    let first_uploaded_ids: Vec<i64> = uploaded_before.keys().copied().collect();
    assert_eq!(
        first_uploaded_ids.len(),
        1,
        "first interrupted run must have uploaded at least one part under a single file_id"
    );
    let initial_file_id = first_uploaded_ids[0];
    let parts_before_resume = uploaded_before[&initial_file_id].len();
    assert!(
        parts_before_resume > 0 && parts_before_resume < 6,
        "expected partial upload progress, got {parts_before_resume} parts"
    );

    // Clear upload delay and resume using a different spelling of the exact same canonical path.
    cluster.faults.update(|f| f.upload_delay = None).await;
    let dotted_path = sub.join("..").join("resume_clip.bin");
    let resumed = engine
        .submit_upload(
            UploadOptions {
                paths: vec![dotted_path],
                chat: Some("testchannel".into()),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("resumed upload across equivalent path spelling");
    assert_eq!(resumed.uploaded.len(), 1);

    // Must reuse the original main file_id (plus 1 file_id for the thumbnail = 2 total, never 3).
    let uploaded_after = cluster.state_snapshot().await.uploaded_parts;
    assert_eq!(
        uploaded_after.len(),
        2,
        "must resume existing main file_id instead of minting a fresh file_id; saw {:?}",
        uploaded_after.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        uploaded_after[&initial_file_id].len(),
        6,
        "resumed upload must complete remaining parts of the original file_id"
    );
    assert!(cluster.sent_records().await[0].has_thumb);

    engine.shutdown().await.expect("shutdown engine");
    backend.shutdown().await;
}

#[tokio::test]
async fn upload_rejects_changed_second_group_member_before_send() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let app = AppConfig {
        threads: 1,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;

    // First file is large enough that the second is still pending when it gets replaced.
    let first = tmp.path().join("a.bin");
    let second = tmp.path().join("b.bin");
    std::fs::write(&first, vec![b'A'; 3 * 1024 * 1024]).expect("write first");
    std::fs::write(&second, b"first").expect("write second");

    cluster
        .faults
        .update(|f| f.upload_delay = Some(Duration::from_millis(80)))
        .await;

    let mut rx = engine.subscribe();
    let res = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.submit_upload(
                UploadOptions {
                    paths: vec![first.clone(), second.clone()],
                    chat: Some("testchannel".into()),
                    group: true,
                    remove: true,
                    ..Default::default()
                },
                engine.cancel_token()
            ),
            async {
                while let Ok(ev) = rx.recv().await {
                    if let EngineEvent::TransferProgress(p) = ev
                        && p.bytes_done > 0
                    {
                        std::fs::write(&second, b"other").expect("edit");
                        return;
                    }
                }
                panic!("missing progress");
            }
        )
    })
    .await
    .expect("upload timed out")
    .0;

    assert!(
        matches!(res, Err(EngineError::Integrity(_))),
        "expected Integrity failure for replaced mid-batch source, got {res:?}"
    );
    assert!(
        cluster.sent_records().await.is_empty(),
        "changed batch member must abort before send_media"
    );
    assert!(first.exists());
    assert_eq!(std::fs::read(&second).expect("read second"), b"other");

    engine.shutdown().await.expect("shutdown engine");
    backend.shutdown().await;
}

#[tokio::test]
async fn photo_upload_with_rm_ignores_and_preserves_sibling_thumb() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 5201,
            access_hash: 6201,
            title: "Photo Thumb Channel".into(),
            username: Some("photothumb".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    let photo_path = tmp.path().join("clip.jpg");
    let thumb_path = tmp.path().join("clip.thumb");
    // Minimal valid JPEG magic bytes.
    std::fs::write(
        &photo_path,
        [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9],
    )
    .expect("write photo");
    std::fs::write(
        &thumb_path,
        [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9],
    )
    .expect("write thumb");

    let summary = engine
        .submit_upload(
            UploadOptions {
                paths: vec![photo_path.clone()],
                chat: Some("photothumb".into()),
                photo: true,
                remove: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("photo upload with sibling .thumb");
    assert_eq!(summary.uploaded.len(), 1);
    assert_eq!(summary.uploaded[0].thumb_path, None);
    assert!(!photo_path.exists(), "--rm must delete uploaded photo");
    assert!(
        thumb_path.exists(),
        "--photo --rm must never delete an unused sibling .thumb"
    );
    assert_eq!(summary.removed_files, vec![photo_path]);
    // Only the photo itself (1 file_id) must have been uploaded, never the unused .thumb.
    assert_eq!(cluster.state_snapshot().await.uploaded_parts.len(), 1);
    let sent = cluster.sent_records().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].media_kind, "photo");
    assert!(!sent[0].has_thumb);

    engine.shutdown().await.expect("shutdown engine");
    backend.shutdown().await;
}
