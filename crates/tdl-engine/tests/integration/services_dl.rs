use std::time::Duration;

use crate::common::{ActiveDownload, minimal_png_bytes, setup_engine};
use sha2::{Digest as _, Sha256};
use tdl_core::AppConfig;
use tdl_engine::{
    ChatExportOptions, ChatExportType, DownloadOptions, EngineError, EngineEvent, ForwardMode,
    ForwardOptions, UploadOptions,
};
use tdl_testkit::{
    MockChannelSpec, MockChatSpec, MockFileSeedOptions, MockMessageExtras, MockMessageSpec,
    MockTelegramCluster,
};

async fn download_channel() -> MockTelegramCluster {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            200_111,
            "DL Channel",
            Some("dlchan"),
        ))
        .await;
    cluster
}

#[tokio::test]
async fn grouped_takeout_download_finishes_all_twelve_items() {
    let cluster = download_channel().await;
    let mut expected_hashes = Vec::new();
    for i in 1..=12i32 {
        let payload = MockTelegramCluster::deterministic_bytes(16_384, i as u8);
        expected_hashes.push((i, Sha256::digest(&payload).to_vec()));
        cluster.seed_file(5000 + i64::from(i), payload).await;
        cluster
            .seed_message(MockMessageSpec {
                grouped_id: Some(77_001),
                ..MockMessageSpec::new(2001, i, format!("album {i}"))
                    .with_file(5000 + i64::from(i), format!("item_{i}.bin"))
            })
            .await;
    }

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let dl_dir = tmp.path().join("downloads");
    let sum_album = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec!["https://t.me/c/2001/1".to_string()],
                group: true,
                takeout: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("12-item group download");
    assert_eq!(sum_album.completed.len(), 12);
    for (id, hash) in expected_hashes {
        let p = dl_dir.join(format!("2001_{id}_item_{id}.bin"));
        assert_eq!(
            Sha256::digest(std::fs::read(&p).expect("test")).to_vec(),
            hash
        );
    }

    // Verify takeout RPCs were issued
    let rpc_log = cluster.dc1_media.metrics().await.request_log;
    assert!(rpc_log.iter().any(|r| r.takeout_id.is_some()));

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

async fn channel_with_png() -> MockTelegramCluster {
    let cluster = download_channel().await;
    cluster.seed_file(6050, minimal_png_bytes()).await;
    cluster
        .seed_message_rich(
            MockMessageSpec::new(2001, 50, "png item").with_file(6050, "photo.bin"),
            MockMessageExtras {
                mime_type: Some("image/png".into()),
                ..Default::default()
            },
        )
        .await;
    cluster
}

#[tokio::test]
async fn rewritten_download_preserves_timestamp_notifies_deletions_and_skips_matching_content() {
    let cluster = channel_with_png().await;
    let png_hash = Sha256::digest(minimal_png_bytes()).to_vec();
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let dl_dir = tmp.path().join("downloads");
    let mut rx = engine.subscribe();

    let sum_rewrite = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec![
                    "https://t.me/dlchan/50".to_string(),
                    "https://t.me/c/2001/999".to_string(),
                ],
                rewrite_ext: true,
                skip_same: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("rewrite ext + deleted msg");
    assert_eq!(sum_rewrite.completed.len(), 1);
    assert_eq!(sum_rewrite.skipped_deleted, 1);
    assert_eq!(sum_rewrite.deleted_ids, vec!["2001/999".to_string()]);
    let rewritten_path = dl_dir.join("2001_50_photo.png");
    assert!(rewritten_path.exists());
    assert_eq!(
        Sha256::digest(std::fs::read(&rewritten_path).expect("test")).to_vec(),
        png_hash
    );
    // The rename to the sniffed extension keeps the server-provided mtime.
    let rewritten_mtime = std::fs::metadata(&rewritten_path)
        .and_then(|meta| meta.modified())
        .expect("rewritten mtime")
        .duration_since(std::time::UNIX_EPOCH)
        .expect("epoch")
        .as_secs();
    assert_eq!(rewritten_mtime, 1_700_000_000);

    let mut saw_deleted_notice = false;
    while let Ok(ev) = rx.try_recv() {
        if let EngineEvent::LogNotice { message, .. } = ev
            && message.contains("2001/999")
        {
            saw_deleted_notice = true;
        }
    }
    assert!(saw_deleted_notice);

    // Repeat with --rewrite-ext --skip-same: must skip with zero upload.getFile RPCs!
    let get_file_calls = async || {
        cluster
            .dc1_media
            .metrics()
            .await
            .request_log
            .iter()
            .filter(|r| r.constructor_id == 0xbe53_35be)
            .count()
    };
    let before_get_file = get_file_calls().await;
    let sum_skip = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec!["https://t.me/c/2001/50".to_string()],
                rewrite_ext: true,
                skip_same: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("skip same post rewrite");
    assert_eq!(sum_skip.skipped_existing, 1);
    assert_eq!(sum_skip.completed.len(), 0);
    assert_eq!(before_get_file, get_file_calls().await);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn templates_can_name_folders_after_channels_and_groups() {
    let cluster = channel_with_png().await;
    cluster
        .seed_chat(MockChatSpec {
            id: 3001,
            title: "Family: photos".into(),
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_message(MockMessageSpec::new(3001, 7, "group item").with_file(6050, "photo.bin"))
        .await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let export = tmp.path().join("group.json");
    std::fs::write(
        &export,
        r#"{"id":3001,"type":"chat","messages":[{"id":7,"type":"message","file":"photo.bin"}]}"#,
    )
    .expect("write export");

    let dl_dir = tmp.path().join("downloads");
    let summary = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                template: "{{ filenamify .DialogTitle }}/{{ .FileName }}".to_string(),
                sources: vec![
                    "https://t.me/c/2001/50".to_string(),
                    export.display().to_string(),
                ],
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("download with chat titles");
    assert_eq!(summary.completed.len(), 2);
    assert!(dl_dir.join("DL Channel/photo.bin").exists());
    assert!(dl_dir.join("Family! photos/photo.bin").exists());

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn unsafe_templates_and_missing_files_fail_without_publication() {
    let cluster = channel_with_png().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let dl_dir = tmp.path().join("downloads");
    let trav = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                template: "../../{{ .FileName }}".to_string(),
                sources: vec!["https://t.me/c/2001/50".to_string()],
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    assert!(matches!(trav, Err(EngineError::UnsafePath(_))));

    // Deliberately point to an unseeded file.
    cluster
        .seed_message(
            MockMessageSpec::new(2001, 60, "missing file").with_file(999_999, "broken.bin"),
        )
        .await;
    let err_dl = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec!["https://t.me/c/2001/60".to_string()],
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    assert!(err_dl.is_err());
    assert!(!dl_dir.join("2001_60_broken.bin").exists());
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn serving_a_single_message_only_allows_its_own_bytes() {
    let cluster = channel_with_png().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    cluster.clear_audit_log().await;
    let sources = vec!["https://t.me/c/2001/50".to_string(); 101];
    let session = engine
        .prepare_serve_session(&sources, false, &engine.cancel_token())
        .await
        .expect("prepare serve");
    let log = cluster.audit_log().await;
    assert_eq!(
        log.iter()
            .filter(|r| r.rpc_name == "channels.getMessages")
            .count(),
        1,
        "repeated IDs should not spill into another batch"
    );
    let entries = session.allowlist.list();
    assert_eq!(entries.len(), 1);
    assert!(session.takeout_lease.is_none());
    assert!(session.allowlist.get(2001, 50).is_some());
    assert!(session.allowlist.get(2001, 999).is_none());
    let reader = engine.open_serve_reader_with_options(entries[0].clone(), None);
    let bytes = reader
        .read_range(0, 8, &engine.cancel_token())
        .await
        .expect("serve range");
    assert_eq!(
        &bytes[..],
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

async fn linked_chats() -> MockTelegramCluster {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            6001,
            600_111,
            "Main Chan",
            Some("main6001"),
        ))
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            forum: true,
            ..MockChannelSpec::megagroup(6002, 600_222, "Discuss Group", Some("disc6002"))
        })
        .await;
    cluster.set_channel_linked_chat(6001, 6002).await;
    cluster
}

async fn seed_post(cluster: &MockTelegramCluster) -> Vec<u8> {
    let big_payload = MockTelegramCluster::deterministic_bytes(1_048_576, 0x7a);
    let big_hash = Sha256::digest(&big_payload).to_vec();
    cluster.seed_file(9100, big_payload).await;
    cluster
        .seed_message_rich(
            MockMessageSpec::new(6001, 11, "big post").with_file(9100, "big_file.bin"),
            MockMessageExtras {
                date: Some(1_700_000_100),
                ..Default::default()
            },
        )
        .await;
    big_hash
}

#[tokio::test]
async fn continue_preserves_partial_bytes_while_restart_starts_from_zero() {
    let cluster = linked_chats().await;
    let big_hash = seed_post(&cluster).await;
    let (tmp, engine, backend) = setup_engine(&cluster, crate::common::single_worker()).await;
    let dl_dir = tmp.path().join("dl_resume");

    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(120)))
        .await;
    let opts = DownloadOptions {
        dir: dl_dir.clone(),
        sources: vec!["https://t.me/c/6001/11".to_string()],
        continue_resume: true,
        ..Default::default()
    };
    let paused = ActiveDownload::start(&engine, &opts).await.pause().await;

    cluster.faults.update(|f| f.chunk_delay = None).await;
    let resumed = engine
        .submit_download(opts, engine.cancel_token())
        .await
        .expect("continue resume succeeds");
    assert_eq!(resumed.completed.len(), 1);
    assert_eq!(resumed.completed[0].task_id, paused);
    assert!(
        resumed.completed[0].resumed_bytes >= 524_288,
        "expected --continue to resume persisted bytes, got {}",
        resumed.completed[0].resumed_bytes
    );
    assert_eq!(
        Sha256::digest(std::fs::read(&resumed.completed[0].destination).expect("test")).to_vec(),
        big_hash
    );

    // --restart re-downloads cleanly even when file already exists (with overwrite=true)
    let restarted = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec!["https://t.me/c/6001/11".to_string()],
                restart: true,
                overwrite: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("restart succeeds");
    assert_eq!(restarted.completed.len(), 1);
    assert_eq!(restarted.completed[0].resumed_bytes, 0);
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn comment_download_resolves_the_linked_discussion() {
    let cluster = linked_chats().await;
    seed_post(&cluster).await;
    cluster
        .seed_message_rich(
            MockMessageSpec::new(6002, 12, "comment file").with_file(9100, "comment.bin"),
            MockMessageExtras {
                date: Some(1_700_000_200),
                ..Default::default()
            },
        )
        .await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let comment_dl = engine
        .submit_download(
            DownloadOptions {
                dir: tmp.path().join("comments"),
                sources: vec!["https://t.me/c/6001/11?comment=12".to_string()],
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("comment link download");
    assert!(
        comment_dl.completed[0]
            .destination
            .file_name()
            .expect("test")
            .to_str()
            .expect("test")
            .starts_with("6002_12_")
    );
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn chat_download_takes_a_whole_chat_or_only_one_thread() {
    let cluster = linked_chats().await;
    seed_post(&cluster).await;
    cluster
        .seed_message_rich(
            MockMessageSpec::new(6001, 12, "text only"),
            MockMessageExtras {
                has_media: false,
                ..Default::default()
            },
        )
        .await;
    // Comments on post 11 and an unrelated message share the discussion group.
    for (id, thread) in [(21, Some(11)), (22, Some(11)), (23, None)] {
        cluster
            .seed_message_rich(
                MockMessageSpec::new(6002, id, "comment").with_file(9100, "comment.bin"),
                MockMessageExtras {
                    reply_to_top_id: thread,
                    ..Default::default()
                },
            )
            .await;
    }
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    for (chat, topic, desc, expected) in [
        ("@main6001", None, false, vec![(6001, 11)]),
        ("6001", Some(11), false, vec![(6002, 21), (6002, 22)]),
        (
            "disc6002",
            None,
            true,
            vec![(6002, 23), (6002, 22), (6002, 21)],
        ),
        ("disc6002", Some(11), true, vec![(6002, 22), (6002, 21)]),
    ] {
        let (items, summary) = engine
            .preview_download(
                DownloadOptions {
                    dir: tmp.path().join("downloads"),
                    chat: Some(chat.to_string()),
                    topic,
                    desc,
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect("chat preview");
        let got: Vec<_> = items
            .iter()
            .map(|item| (item.peer_id, item.message_id))
            .collect();
        assert_eq!(got, expected, "{chat} {topic:?}");
        assert_eq!(summary.skipped_filtered, 0);
    }
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn incremental_download_takes_new_messages_and_retries_unfinished_ones() {
    let cluster = download_channel().await;
    let post = async |id: i32, file_id: i64| {
        cluster
            .seed_message(
                MockMessageSpec::new(2001, id, "post").with_file(file_id, format!("{id}.bin")),
            )
            .await;
    };
    cluster.seed_file(7001, vec![1; 64]).await;
    post(1, 7001).await;
    // The bytes of this file are not there yet.
    post(2, 7002).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let opts = DownloadOptions {
        dir: tmp.path().join("downloads"),
        chat: Some("@dlchan".into()),
        incremental: true,
        ..Default::default()
    };
    let run = async |opts: &DownloadOptions| {
        let summary = engine
            .submit_download(opts.clone(), engine.cancel_token())
            .await
            .expect("incremental download");
        let mut ids: Vec<_> = summary.completed.iter().map(|c| c.message_id).collect();
        ids.sort_unstable();
        (ids, summary.failed.len())
    };

    assert_eq!(run(&opts).await, (vec![1], 1));
    std::fs::remove_file(opts.dir.join("2001_1_1.bin")).expect("move the file away");

    // A preview does not move the position.
    cluster.seed_file(7002, vec![2; 64]).await;
    post(3, 7001).await;
    for _ in 0..2 {
        let (items, _) = engine
            .preview_download(opts.clone(), engine.cancel_token())
            .await
            .expect("preview");
        let ids: Vec<_> = items.iter().map(|item| item.message_id).collect();
        assert_eq!(ids, [2, 3]);
    }
    // A run that starts too early waits for the other one.
    let (first, second) = tokio::join!(run(&opts), run(&opts));
    let mut results = [first, second];
    results.sort_unstable();
    assert_eq!(results, [(vec![], 0), (vec![2, 3], 0)]);

    // An idle watch poll needs neither a title for file names nor a new position.
    let db = rusqlite::Connection::open(engine.storage().db_path()).expect("open");
    let position_time = || {
        db.query_row(
            "SELECT updated_at_ms FROM app_metadata WHERE key GLOB 'dl_position:*'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .expect("position")
    };
    db.execute(
        "UPDATE app_metadata SET updated_at_ms = 1 WHERE key GLOB 'dl_position:*'",
        [],
    )
    .expect("set position time");
    cluster.clear_audit_log().await;
    let with_title = DownloadOptions {
        template: "{{ .DialogTitle }}/{{ .FileName }}".into(),
        ..opts.clone()
    };
    assert_eq!(run(&with_title).await, (vec![], 0));
    let calls = cluster.audit_log().await;
    assert!(
        !calls
            .iter()
            .any(|rpc| rpc.rpc_name == "channels.getChannels")
    );
    assert_eq!(position_time(), 1);

    cluster.clear_audit_log().await;
    cluster
        .seed_message_rich(
            MockMessageSpec::new(2001, 4, "text only"),
            MockMessageExtras {
                has_media: false,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(run(&with_title).await, (vec![], 0));
    assert_ne!(position_time(), 1);
    let calls = cluster.audit_log().await;
    assert_eq!(
        calls
            .iter()
            .filter(|rpc| rpc.rpc_name == "messages.getHistory")
            .count(),
        1
    );

    // Other filters and --restart look at the whole chat again.
    let filtered = DownloadOptions {
        include_exts: vec!["bin".into()],
        ..opts.clone()
    };
    assert_eq!(run(&filtered).await, (vec![1], 0));
    std::fs::remove_file(opts.dir.join("2001_3_3.bin")).expect("move the file away");
    let restarted = DownloadOptions {
        restart: true,
        ..opts.clone()
    };
    assert_eq!(run(&restarted).await, (vec![3], 0));

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn video_quality_picks_a_converted_version_and_refreshes_its_reference() {
    let cluster = download_channel().await;
    for (file_id, size) in [(7010, 4000), (7011, 2000), (7012, 1000), (7013, 900)] {
        let options = MockFileSeedOptions {
            file_ref: Some(vec![1]),
            refreshed_ref: Some(vec![2]),
            ref_expired: true,
            ..Default::default()
        };
        cluster
            .seed_file_with_options(file_id, vec![1; size], options)
            .await;
    }
    cluster
        .seed_message_rich(
            MockMessageSpec::new(2001, 1, "video").with_file(7010, "clip.mkv"),
            MockMessageExtras {
                mime_type: Some("video/x-matroska".into()),
                video_height: Some(1080),
                alt_videos: vec![(7011, 720), (7012, 480), (7013, 480)],
                ..Default::default()
            },
        )
        .await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let opts = DownloadOptions {
        dir: tmp.path().join("downloads"),
        sources: vec!["https://t.me/dlchan/1".into()],
        ..Default::default()
    };
    for (video_quality, name, size) in [
        (None, "clip.mkv", 4000),
        (Some(2160), "clip.mkv", 4000),
        (Some(1080), "clip.mkv", 4000),
        (Some(720), "720p_clip.mp4", 2000),
        // Nothing at 700, so the next lower quality, and the smaller of two files.
        (Some(700), "480p_clip.mp4", 900),
        (Some(144), "480p_clip.mp4", 900),
    ] {
        let opts = DownloadOptions {
            video_quality,
            ..opts.clone()
        };
        let (items, _) = engine
            .preview_download(opts, engine.cancel_token())
            .await
            .expect("preview");
        assert!(items[0].destination.ends_with(format!("2001_1_{name}")));
        assert_eq!(items[0].total_bytes, Some(size));
    }

    let opts = DownloadOptions {
        video_quality: Some(720),
        ..opts
    };
    let summary = engine
        .submit_download(opts.clone(), engine.cancel_token())
        .await
        .expect("download after the reference expired");
    let destination = &summary.completed[0].destination;
    assert_eq!(std::fs::read(destination).expect("read").len(), 2000);

    cluster.faults.update(|f| f.ignore_alt_videos = true).await;
    let (items, summary) = engine
        .preview_download(opts, engine.cancel_token())
        .await
        .expect("preview of the original");
    assert_eq!(items[0].total_bytes, Some(4000));
    assert_eq!(summary.warnings.len(), 1);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn exported_messages_feed_media_download_and_text_forwarding() {
    let cluster = linked_chats().await;
    seed_post(&cluster).await;
    // Text-only message for forward export JSON
    cluster
        .seed_message_rich(
            MockMessageSpec::new(6001, 13, "pure text message"),
            MockMessageExtras {
                has_media: false,
                date: Some(1_700_000_300),
                ..Default::default()
            },
        )
        .await;
    // 2-item album for forward --single --desc (newer timestamps monotonic with ID)
    for idx in 1..=2i32 {
        cluster
            .seed_message_rich(
                MockMessageSpec {
                    grouped_id: Some(888),
                    ..MockMessageSpec::new(6001, 20 + idx, format!("alb {idx}"))
                        .with_file(9100, format!("alb_{idx}.bin"))
                },
                MockMessageExtras {
                    date: Some(1_700_000_400 + idx * 10),
                    ..Default::default()
                },
            )
            .await;
    }
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    let exp_json_path = tmp.path().join("chat_6001.json");
    engine
        .export_chat(
            ChatExportOptions {
                chat: Some("6001".into()),
                export_type: ChatExportType::Time {
                    start: Some(1_700_000_050),
                    end: Some(1_700_000_350),
                },
                all: true,
                output: exp_json_path.clone(),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("time export");

    let dl_from_file = engine
        .submit_download(
            DownloadOptions {
                dir: tmp.path().join("dl_from_export"),
                sources: vec![exp_json_path.display().to_string()],
                include_exts: vec!["bin".to_string()],
                min_size: Some(1_048_576),
                desc: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("dl from export file");
    assert_eq!(dl_from_file.completed.len(), 1);

    // Forward from export JSON (msg 11 media + msg 13 text-only) in Clone mode
    let fwd_exp = engine
        .submit_forward(
            ForwardOptions {
                from: vec![exp_json_path.display().to_string()],
                to: Some("disc6002".to_string()),
                mode: ForwardMode::Clone,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("forward from export json");
    assert_eq!(fwd_exp.cloned_count, 2);
    let recs = cluster.sent_records().await;
    assert_eq!(recs.len(), 2);

    // Forward --single --desc on 2-item album -> 2 separate ForwardMessages in descending order
    cluster.clear_sent_records().await;
    let fwd_single = engine
        .submit_forward(
            ForwardOptions {
                from: vec![
                    "https://t.me/c/6001/21".to_string(),
                    "https://t.me/c/6001/22".to_string(),
                ],
                to: Some("disc6002".to_string()),
                topic_id: Some(42),
                single: true,
                desc: true,
                silent: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("single desc forward");
    assert_eq!(fwd_single.forwarded_count, 2);
    let recs = cluster.sent_records().await;
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].forwarded_msg_ids, vec![22]);
    assert_eq!(recs[1].forwarded_msg_ids, vec![21]);
    assert_eq!(recs[0].reply_to_top_id, Some(42));
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn upload_rejects_empty_input_and_sends_invalid_mp4_as_a_document_in_topic() {
    let cluster = linked_chats().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let up_edge_dir = tmp.path().join("up_edge");
    std::fs::create_dir_all(&up_edge_dir).expect("test");
    let empty_file = up_edge_dir.join("empty.bin");
    std::fs::write(&empty_file, b"").expect("test");
    assert!(matches!(
        engine
            .submit_upload(
                UploadOptions {
                    paths: vec![empty_file],
                    chat: Some("disc6002".into()),
                    ..Default::default()
                },
                engine.cancel_token()
            )
            .await,
        Err(EngineError::InvalidInput(_))
    ));

    // Corrupt MP4 (ftypmp42 without moov) falls back to Document without error
    let fake_mp4 = up_edge_dir.join("broken.mp4");
    std::fs::write(&fake_mp4, b"\x00\x00\x00\x14ftypisom\x00\x00\x02\x00isom").expect("test");
    let up_fallback = engine
        .submit_upload(
            UploadOptions {
                paths: vec![fake_mp4],
                chat: Some("disc6002".into()),
                topic_id: Some(9),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("corrupt mp4 falls back to document");
    assert_eq!(up_fallback.uploaded.len(), 1);
    let recs = cluster.sent_records().await;
    assert!(!recs[0].has_video_meta);
    assert_eq!(recs[0].reply_to_msg_id, Some(9));
    assert_eq!(recs[0].reply_to_top_id, None);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
