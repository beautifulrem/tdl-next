use std::fs::FileTimes;
use std::io::Write as _;
use std::time::{Duration, UNIX_EPOCH};

use crate::common::{minimal_jpeg_bytes, minimal_png_bytes, setup_engine, synthetic_mp4_bytes};
use tdl_core::AppConfig;
use tdl_engine::{
    CancelToken, ChatExportOptions, ChatExportType, EngineError, EngineEvent, ForwardMode,
    ForwardOptions, UploadOptions,
};
use tdl_protocol::{ChatBackend, PeerIdKind};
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

mod albums;
mod removal;
