use std::time::Duration;

use crate::common::{minimal_png_bytes, setup_engine};
use sha2::{Digest as _, Sha256};
use tdl_core::AppConfig;
use tdl_engine::{
    CancelToken, ChatExportOptions, ChatExportType, DownloadOptions, EngineError, EngineEvent,
    ForwardMode, ForwardOptions, UploadOptions,
};
use tdl_testkit::{MockChannelSpec, MockMessageExtras, MockMessageSpec, MockTelegramCluster};

#[tokio::test]
async fn dl_grouped_12_items_deadlock_free_post_rewrite_skip_same_deleted_and_serve_allowlist() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 200_111,
            title: "DL Channel".into(),
            username: Some("dlchan".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    // Seed 12-item album (> 10 to prove zero Go chan(10) deadlock)
    let mut expected_hashes = Vec::new();
    for i in 1..=12i32 {
        let payload = MockTelegramCluster::deterministic_bytes(16_384, i as u8);
        expected_hashes.push((i, Sha256::digest(&payload).to_vec()));
        cluster.seed_file(5000 + i64::from(i), payload).await;
        cluster
            .seed_message(MockMessageSpec {
                id: i,
                peer_id: 2001,
                grouped_id: Some(77_001),
                text: format!("album {i}"),
                file_id: 5000 + i64::from(i),
                file_name: format!("item_{i}.bin"),
                dc_id: 1,
                file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
            })
            .await;
    }

    // Seed a PNG disguised as photo.bin (msg 50) for --rewrite-ext + --skip-same
    let png = minimal_png_bytes();
    let png_hash = Sha256::digest(&png).to_vec();
    cluster.seed_file(6050, png).await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 50,
                peer_id: 2001,
                grouped_id: None,
                text: "png item".into(),
                file_id: 6050,
                file_name: "photo.bin".into(),
                dc_id: 1,
                file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
            },
            MockMessageExtras {
                mime_type: Some("image/png".into()),
                ..Default::default()
            },
        )
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let dl_dir = tmp.path().join("downloads");
    let mut rx = engine.subscribe();

    // 1. Download 12-item album via --group from item #1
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

    // 2. --rewrite-ext + --skip-same + deleted message 999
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
    let before_get_file = cluster
        .dc1_media
        .metrics()
        .await
        .request_log
        .iter()
        .filter(|r| r.constructor_id == 0xbe53_35be)
        .count();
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
    let after_get_file = cluster
        .dc1_media
        .metrics()
        .await
        .request_log
        .iter()
        .filter(|r| r.constructor_id == 0xbe53_35be)
        .count();
    assert_eq!(before_get_file, after_get_file);

    // 3. Path traversal in --template must fail with UnsafePath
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

    // 4. Real transfer failure must NOT be swallowed
    cluster
        .seed_message(MockMessageSpec {
            id: 60,
            peer_id: 2001,
            grouped_id: None,
            text: "missing file".into(),
            file_id: 999_999, // unseeded -> LOCATION_INVALID
            file_name: "broken.bin".into(),
            dc_id: 1,
            file_ref: vec![1, 2, 3],
        })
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

    // 5. prepare_serve_session builds allowlist + readable range stream
    let session = engine
        .prepare_serve_session(
            &["https://t.me/c/2001/50".to_string()],
            false,
            &engine.cancel_token(),
        )
        .await
        .expect("prepare serve");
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

#[tokio::test]
async fn dl_continue_restart_comment_link_export_json_and_up_forward_edge_cases() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 6001,
            access_hash: 600_111,
            title: "Main Chan".into(),
            username: Some("main6001".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 6002,
            access_hash: 600_222,
            title: "Discuss Group".into(),
            username: Some("disc6002".into()),
            broadcast: false,
            megagroup: true,
            forum: true,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster.set_channel_linked_chat(6001, 6002).await;

    // 1 MiB file for --continue / --restart testing + comment message in 6002 + text-only msg
    let big_payload = MockTelegramCluster::deterministic_bytes(1_048_576, 0x7a);
    let big_hash = Sha256::digest(&big_payload).to_vec();
    cluster.seed_file(9100, big_payload).await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 11,
                peer_id: 6001,
                grouped_id: None,
                text: "big post".into(),
                file_id: 9100,
                file_name: "big_file.bin".into(),
                dc_id: 1,
                file_ref: vec![1, 2, 3],
            },
            MockMessageExtras {
                date: Some(1_700_000_100),
                ..Default::default()
            },
        )
        .await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 12,
                peer_id: 6002,
                grouped_id: None,
                text: "comment file".into(),
                file_id: 9100,
                file_name: "comment.bin".into(),
                dc_id: 1,
                file_ref: vec![1, 2, 3],
            },
            MockMessageExtras {
                date: Some(1_700_000_200),
                ..Default::default()
            },
        )
        .await;
    // Text-only message for forward export JSON
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 13,
                peer_id: 6001,
                grouped_id: None,
                text: "pure text message".into(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
                file_ref: Vec::new(),
            },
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
                    id: 20 + idx,
                    peer_id: 6001,
                    grouped_id: Some(888),
                    text: format!("alb {idx}"),
                    file_id: 9100,
                    file_name: format!("alb_{idx}.bin"),
                    dc_id: 1,
                    file_ref: vec![1, 2, 3],
                },
                MockMessageExtras {
                    date: Some(1_700_000_400 + idx * 10),
                    ..Default::default()
                },
            )
            .await;
    }

    let (tmp, engine, backend) = setup_engine(
        &cluster,
        AppConfig {
            threads: 1,
            ..AppConfig::default()
        },
    )
    .await;
    let dl_dir = tmp.path().join("dl_resume");

    // 1. --continue after mid-transfer cancellation, then --restart
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(120)))
        .await;
    let cancel = CancelToken::new();
    let mut rx = engine.subscribe();
    let c2 = cancel.clone();
    let waiter = tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if matches!(ev, EngineEvent::TransferProgress(ref p) if p.bytes_done >= 524_288) {
                c2.cancel();
                return;
            }
        }
    });
    let canceled_res = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec!["https://t.me/c/6001/11".to_string()],
                continue_resume: true,
                ..Default::default()
            },
            cancel,
        )
        .await;
    waiter.abort();
    assert!(matches!(canceled_res, Err(EngineError::Canceled)));

    cluster.faults.update(|f| f.chunk_delay = None).await;
    let resumed = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec!["https://t.me/c/6001/11".to_string()],
                continue_resume: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("continue resume succeeds");
    assert_eq!(resumed.completed.len(), 1);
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

    // 2. ?comment=12 on /c/6001/11 resolves linked discussion chat 6002
    let comment_dl = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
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

    // 3. Export JSON with --all + Time range -> download from export JSON (-i .bin) & forward text-only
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
    cluster.clear_sent_records().await;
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

    // 4. up: 0-byte file error, corrupt .mp4 fallback to Document, and --chat/--topic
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
    cluster.clear_sent_records().await;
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
    assert_eq!(recs[0].reply_to_top_id, Some(9));

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
