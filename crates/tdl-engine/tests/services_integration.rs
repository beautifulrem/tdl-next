use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::AppConfig;
use tdl_engine::{
    CancelToken, ChatExportOptions, ChatExportType, ChatUsersOptions, DownloadOptions,
    EngineConfig, EngineError, EngineEvent, EngineHandle, ForwardMode, ForwardOptions,
    UploadOptions, format_chats_json, format_chats_jsonl, format_chats_table,
};
use tdl_protocol::{BackendConfig, GrammersBackend, LinkTarget, MtprotoBackend, PeerIdKind};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{
    GenericFaultAction, GenericFaultRule, MockChannelSpec, MockChatSpec, MockForumTopicSpec,
    MockMessageExtras, MockMessageSpec, MockTelegramCluster, MockUserSpec,
};
use tempfile::tempdir;

async fn setup_engine(
    cluster: &MockTelegramCluster,
    app: AppConfig,
) -> (tempfile::TempDir, EngineHandle, Arc<GrammersBackend>) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let mut app_cfg = app;
    app_cfg.data_dir = data_dir.clone();
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");

    let backend = Arc::new(
        GrammersBackend::connect(
            cluster.build_client_session(),
            BackendConfig {
                max_lanes_per_dc: app_cfg.pool_size,
                ..BackendConfig::default()
            },
        )
        .await
        .expect("connect backend"),
    );

    let mut cfg = EngineConfig::from_app_config(app_cfg).expect("engine config");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("open engine");

    (tmp, engine, backend)
}

fn minimal_png_bytes() -> Vec<u8> {
    let mut b = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    b.extend_from_slice(&[0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R']);
    b.extend_from_slice(&[0u8; 256]);
    b
}

fn minimal_jpeg_bytes() -> Vec<u8> {
    let mut b = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00,
    ];
    b.extend_from_slice(&[0x11u8; 200]);
    b.extend_from_slice(&[0xFF, 0xD9]);
    b
}

fn synthetic_mp4_bytes(width: u16, height: u16, timescale: u32, duration: u32) -> Vec<u8> {
    let make_box = |tag: &[u8; 4], payload: &[u8]| -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        out
    };
    let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso2avc1mp41");
    let mut mvhd_p = vec![0u8; 100];
    mvhd_p[12..16].copy_from_slice(&timescale.to_be_bytes());
    mvhd_p[16..20].copy_from_slice(&duration.to_be_bytes());
    let mvhd = make_box(b"mvhd", &mvhd_p);

    let mut tkhd_p = vec![0u8; 84];
    tkhd_p[76..80].copy_from_slice(&u32::from(width).wrapping_shl(16).to_be_bytes());
    tkhd_p[80..84].copy_from_slice(&u32::from(height).wrapping_shl(16).to_be_bytes());
    let tkhd = make_box(b"tkhd", &tkhd_p);

    let mut hdlr_p = vec![0u8; 24];
    hdlr_p[8..12].copy_from_slice(b"vide");
    let hdlr = make_box(b"hdlr", &hdlr_p);

    let mut sample_entry = vec![0u8; 78];
    sample_entry[24..26].copy_from_slice(&width.to_be_bytes());
    sample_entry[26..28].copy_from_slice(&height.to_be_bytes());
    let sample = make_box(b"avc1", &sample_entry);
    let mut stsd_p = vec![0u8; 8];
    stsd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&sample);
    let stsd = make_box(b"stsd", &stsd_p);
    let mdia = make_box(
        b"mdia",
        &[hdlr, make_box(b"minf", &make_box(b"stbl", &stsd))].concat(),
    );
    let trak = make_box(b"trak", &[tkhd, mdia].concat());
    let moov = make_box(b"moov", &[mvhd, trak].concat());
    let mdat = make_box(b"mdat", &[0xde, 0xad, 0xbe, 0xef]);
    [ftyp, mdat, moov].concat()
}

#[tokio::test]
async fn protocol_numeric_peer_resolution_bot_api_and_caching() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 555_001,
            title: "Chan 2001".into(),
            username: Some("chan2001".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_chat(MockChatSpec {
            id: 3001,
            title: "Legacy 3001".into(),
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_user(MockUserSpec {
            id: 4001,
            access_hash: 777_001,
            username: Some("alice".into()),
            first_name: Some("Alice".into()),
            last_name: None,
            phone: None,
            photo_id: None,
        })
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    // Bot-API -1002001 -> Channel 2001
    let ch = backend
        .resolve_peer(&LinkTarget::NumericId(-1_000_000_002_001))
        .await
        .expect("bot api channel");
    assert_eq!(ch.kind, PeerIdKind::Channel);
    assert_eq!(ch.id, 2001);
    assert_eq!(ch.access_hash, Some(555_001));

    // Positive numeric channel ID
    let ch_pos = backend
        .resolve_peer(&LinkTarget::NumericId(2001))
        .await
        .expect("pos channel");
    assert_eq!(ch_pos, ch);

    // Negative legacy chat -3001 -> Chat 3001
    let chat = backend
        .resolve_peer(&LinkTarget::NumericId(-3001))
        .await
        .expect("neg chat");
    assert_eq!(chat.kind, PeerIdKind::Chat);
    assert_eq!(chat.id, 3001);

    // Positive numeric user ID
    let usr = backend
        .resolve_peer(&LinkTarget::NumericId(4001))
        .await
        .expect("pos user");
    assert_eq!(usr.kind, PeerIdKind::User);
    assert_eq!(usr.id, 4001);

    // Unknown ID and i64::MIN must return NotFound without panicking
    assert!(
        backend
            .resolve_peer(&LinkTarget::NumericId(9_999_999))
            .await
            .is_err()
    );
    assert!(
        backend
            .resolve_peer(&LinkTarget::NumericId(i64::MIN))
            .await
            .is_err()
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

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

    // 5. prepare_serve_stream builds allowlist + readable range stream
    let (allowlist, entries) = engine
        .prepare_serve_stream(
            &["https://t.me/c/2001/50".to_string()],
            false,
            &engine.cancel_token(),
        )
        .await
        .expect("prepare serve");
    assert_eq!(entries.len(), 1);
    assert!(allowlist.get(2001, 50).await.is_some());
    assert!(allowlist.get(2001, 999).await.is_none());
    let reader = engine.open_serve_reader(entries[0].clone());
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
    assert_eq!(recs[0].reply_to_top_id, Some(7));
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
            file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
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
                file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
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
    assert_eq!(recs[0].reply_to_top_id, Some(42));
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
async fn chat_ls_export_short_batch_replies_and_users_admin_skip() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 5001,
            access_hash: 500_111,
            title: "Broadcast News".into(),
            username: Some("news5001".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 5002,
            access_hash: 500_222,
            title: "Forum Group".into(),
            username: Some("forum5002".into()),
            broadcast: false,
            megagroup: true,
            forum: true,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster.set_channel_linked_chat(5001, 5002).await;
    cluster
        .seed_forum_topics(
            5002,
            vec![MockForumTopicSpec {
                id: 77,
                title: "Topic 77".into(),
                top_message: 15,
                date: 1_700_000_050,
                closed: false,
                pinned: false,
                hidden: false,
            }],
        )
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 5003,
            access_hash: 500_333,
            title: "Blocked Channel".into(),
            username: None,
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster.seed_blocked_peer(3, 5003).await;
    cluster.seed_forbidden_channel(5004, "Forbidden").await;

    cluster
        .seed_user(MockUserSpec {
            id: 9001,
            access_hash: 91,
            username: Some("u1".into()),
            first_name: Some("User".into()),
            last_name: Some("One".into()),
            phone: Some("+1001".into()),
            photo_id: None,
        })
        .await;
    cluster
        .seed_user(MockUserSpec {
            id: 9002,
            access_hash: 92,
            username: Some("bot1".into()),
            first_name: Some("Bot".into()),
            last_name: None,
            phone: None,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel_participants(5002, "recent", vec![9001, 9002])
        .await;
    cluster
        .seed_channel_participants(5002, "bots", vec![9002])
        .await;

    // Seed 12 messages in 5001 (6 media, 6 text-only) and 3 replies in thread 77
    for i in 1..=12i32 {
        let has_media = i % 2 == 0;
        let reply_top = if i >= 10 { Some(77) } else { None };
        cluster
            .seed_message_rich(
                MockMessageSpec {
                    id: i,
                    peer_id: 5001,
                    grouped_id: None,
                    text: format!("msg {i}"),
                    file_id: 7000 + i64::from(i),
                    file_name: format!("file_{i}.bin"),
                    dc_id: 1,
                    file_ref: vec![1, 2],
                },
                MockMessageExtras {
                    date: Some(1_700_000_000 + i * 10),
                    has_media,
                    reply_to_top_id: reply_top,
                    ..Default::default()
                },
            )
            .await;
    }

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    // 1. chat ls: skips blocked (5003) and forbidden (5004), populates forum topics
    let all_chats = engine
        .list_chats(&engine.cancel_token())
        .await
        .expect("list chats");
    assert!(!all_chats.iter().any(|c| c.id == 5003 || c.id == 5004));
    assert!(
        all_chats
            .iter()
            .any(|c| c.id == 5001 && c.dialog_type == "channel")
    );
    let forum = all_chats.iter().find(|c| c.id == 5002).expect("forum");
    assert_eq!(forum.dialog_type, "group");
    assert_eq!(forum.topics.len(), 1);
    assert_eq!(forum.topics[0].title, "Topic 77");
    let tbl = format_chats_table(&all_chats);
    assert!(tbl.contains("Topic 77"));
    assert!(format_chats_json(&all_chats).is_ok());
    assert!(format_chats_jsonl(&all_chats).is_ok());

    // 2. chat export: short-batch (<100), --all, --with-content, --raw, --topic (linked_chat_id)
    let export_all_path = tmp.path().join("export_all.json");
    let exp_all = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("5001".into()),
                export_type: ChatExportType::Id {
                    min_id: Some(3),
                    max_id: Some(10),
                },
                all: true,
                with_content: true,
                raw: true,
                output: export_all_path.clone(),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("export all");
    assert_eq!(exp_all.chat_id, 5001);
    assert_eq!(exp_all.exported_count, 8);
    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&export_all_path).expect("test"))
            .expect("test");
    assert_eq!(parsed["id"], 5001);
    assert_eq!(parsed["messages"].as_array().expect("test").len(), 8);
    assert!(parsed["messages"][0]["raw"].is_object());
    assert!(parsed["messages"][0]["text"].is_string());

    let export_topic_path = tmp.path().join("export_topic.json");
    let exp_topic = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("5001".into()),
                export_type: ChatExportType::Last { count: 2 },
                thread: Some(77),
                all: true,
                output: export_topic_path.clone(),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("export topic");
    assert_eq!(exp_topic.chat_id, 5002); // linked_chat_id!
    assert_eq!(exp_topic.exported_count, 2);

    // 3. chat users: partial-skip on CHAT_ADMIN_REQUIRED for admins/kicked/banned
    cluster
        .faults
        .update(|f| {
            f.chat_admin_required_filters
                .extend(["admins", "kicked", "banned"].map(str::to_string));
        })
        .await;
    let users_out = tmp.path().join("users.json");
    let u_sum = engine
        .export_users(
            ChatUsersOptions {
                chat: "5002".into(),
                output: users_out.clone(),
                raw: false,
            },
            engine.cancel_token(),
        )
        .await
        .expect("export users partial skip");
    assert_eq!(u_sum.users_count, 2);
    assert_eq!(u_sum.bots_count, 1);
    assert_eq!(u_sum.skipped_buckets, vec!["admins", "kicked", "banned"]);
    let u_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&users_out).expect("test")).expect("test");
    assert_eq!(u_json["id"], 5002);
    assert_eq!(u_json["users"].as_array().expect("test").len(), 2);
    assert_eq!(u_json["admins"].as_array().expect("test").len(), 0);

    // Reject User peer in export_users
    let user_err = engine
        .export_users(
            ChatUsersOptions {
                chat: "9001".into(),
                output: tmp.path().join("bad_users.json"),
                raw: false,
            },
            engine.cancel_token(),
        )
        .await;
    assert!(matches!(user_err, Err(EngineError::InvalidInput(_))));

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
        .update(|f| f.chunk_delay = Some(Duration::from_millis(80)))
        .await;
    let cancel = CancelToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        c2.cancel();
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
                file_ref: vec![1, 2, 3],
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
                    file_ref: vec![4, 5, 6],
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
    assert_eq!(recs[0].album_captions[0], "open item 1");
    assert!(recs[0].album_captions[1..].iter().all(|c| c.is_empty()));
    assert!(recs[1].album_captions[1..].iter().all(|c| c.is_empty()));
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
    assert!(recs[0].album_captions[1..].iter().all(|c| c.is_empty()));
    assert!(recs[1].album_captions[1..].iter().all(|c| c.is_empty()));
    assert!(recs.iter().all(|r| !r.existing_media));

    let staging_dir = tmp.path().join("state").join("staging");
    if staging_dir.exists() {
        assert_eq!(std::fs::read_dir(&staging_dir).expect("read").count(), 0);
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn r2_regression_dl_rewrite_ext_orphan_cleanup_and_20_item_group_from_anchor_1() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7201,
            access_hash: 720_111,
            title: "DL Reg Chan".into(),
            username: Some("dlreg7201".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    // Seed PNG disguised as media.bin (msg 50)
    let png = minimal_png_bytes();
    let png_hash = Sha256::digest(&png).to_vec();
    cluster.seed_file(7250, png).await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 50,
                peer_id: 7201,
                grouped_id: None,
                text: "png".into(),
                file_id: 7250,
                file_name: "media.bin".into(),
                dc_id: 1,
                file_ref: vec![1, 2],
            },
            MockMessageExtras {
                mime_type: Some("image/png".into()),
                ..Default::default()
            },
        )
        .await;

    // Seed 20-item album (1..=20) in separate channel 7202 to test anchor #1 >16 discovery
    cluster
        .seed_channel(MockChannelSpec {
            id: 7202,
            access_hash: 720_222,
            title: "DL Album 20".into(),
            username: Some("dlalb20".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    for i in 1..=20i32 {
        let payload = MockTelegramCluster::deterministic_bytes(2048, i as u8);
        cluster.seed_file(7300 + i64::from(i), payload).await;
        cluster
            .seed_message(MockMessageSpec {
                id: i,
                peer_id: 7202,
                grouped_id: Some(720_220),
                text: format!("alb20 {i}"),
                file_id: 7300 + i64::from(i),
                file_name: format!("alb_{i}.bin"),
                dc_id: 1,
                file_ref: vec![9, 9],
            })
            .await;
    }

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let dl_dir = tmp.path().join("dl_reg");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");

    // 1. Pre-populate mismatched 7-byte rewritten target 7201_50_media.png
    let target_png = dl_dir.join("7201_50_media.png");
    let orphan_bin = dl_dir.join("7201_50_media.bin");
    std::fs::write(&target_png, b"corrupt").expect("write corrupt");
    // Run --rewrite-ext --skip-same with overwrite=false: must fail with InvalidInput AND clean orphan
    let err = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec!["https://t.me/c/7201/50".to_string()],
                rewrite_ext: true,
                skip_same: true,
                overwrite: false,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await;
    assert!(
        matches!(err, Err(EngineError::InvalidInput(_))),
        "expected typed InvalidInput, got {err:?}"
    );
    assert!(
        !orphan_bin.exists(),
        "orphaned pre-rewrite .bin must be cleaned up on maybe_rewrite_ext failure"
    );
    assert_eq!(std::fs::read(&target_png).expect("read"), b"corrupt");

    // Subsequent run with overwrite=true must re-download and replace stale .png!
    let ok = engine
        .submit_download(
            DownloadOptions {
                dir: dl_dir.clone(),
                sources: vec!["https://t.me/c/7201/50".to_string()],
                rewrite_ext: true,
                skip_same: true,
                overwrite: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("overwrite stale rewritten target");
    assert_eq!(ok.completed.len(), 1);
    assert_eq!(ok.skipped_existing, 0);
    assert!(!orphan_bin.exists());
    assert_eq!(
        Sha256::digest(std::fs::read(&target_png).expect("read")).to_vec(),
        png_hash
    );

    // 2. 20-item --group from anchor #1 discovers all 20 items and passes takeout_id on get_history
    let alb_dir = tmp.path().join("dl_alb20");
    let sum20 = engine
        .submit_download(
            DownloadOptions {
                dir: alb_dir.clone(),
                sources: vec!["https://t.me/c/7202/1".to_string()],
                group: true,
                takeout: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("20-item album from anchor #1");
    assert_eq!(sum20.completed.len(), 20);
    for i in 1..=20 {
        assert!(alb_dir.join(format!("7202_{i}_alb_{i}.bin")).exists());
    }
    // messages.getHistory constructor_id = 0x4423e6c5
    let rpc_log = cluster.dc1_primary.metrics().await.request_log;
    assert!(
        rpc_log
            .iter()
            .any(|r| r.constructor_id == 0x4423_e6c5 && r.takeout_id.is_some()),
        "expand_grouped_messages should propagate takeout_id to get_history"
    );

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
                peer_id: 7501,
                grouped_id: None,
                text: "reply".into(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
                file_ref: Vec::new(),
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
                file_ref: Vec::new(),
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
                file_ref: Vec::new(),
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
            file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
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
async fn dl_mixed_partial_batch_returns_summary_while_total_failure_errors() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7301,
            access_hash: 730_111,
            title: "Partial Batch".into(),
            username: Some("partialbatch".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let ok_bytes = MockTelegramCluster::deterministic_bytes(64 * 1024, 0x33);
    let ok_hash = Sha256::digest(&ok_bytes).to_vec();
    cluster.seed_file(73_010, ok_bytes).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 10,
            peer_id: 7301,
            grouped_id: None,
            text: "ok item".into(),
            file_id: 73_010,
            file_name: "ok.bin".into(),
            dc_id: 1,
            file_ref: vec![1, 2, 3],
        })
        .await;
    cluster
        .seed_message(MockMessageSpec {
            id: 20,
            peer_id: 7301,
            grouped_id: None,
            text: "missing item".into(),
            file_id: 999_999, // unseeded -> LOCATION_INVALID
            file_name: "broken.bin".into(),
            dc_id: 1,
            file_ref: vec![4, 5, 6],
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mixed_dir = tmp.path().join("mixed");
    let total_fail_dir = tmp.path().join("total_fail");

    // 1. Mixed partial batch (1 success + 1 failure) returns Ok(summary) with both completed & failed
    let mixed = engine
        .submit_download(
            DownloadOptions {
                dir: mixed_dir.clone(),
                sources: vec![
                    "https://t.me/c/7301/10".to_string(),
                    "https://t.me/c/7301/20".to_string(),
                ],
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("mixed partial batch must return Ok(DownloadSummary)");

    assert_eq!(mixed.completed.len(), 1);
    assert_eq!(mixed.failed.len(), 1);
    assert_eq!(mixed.failed[0].0, "7301/20");
    assert!(
        mixed.failed[0].1.contains("LOCATION_INVALID") || mixed.failed[0].1.contains("not found"),
        "unexpected failure reason: {}",
        mixed.failed[0].1
    );
    let ok_dest = mixed_dir.join("7301_10_ok.bin");
    assert!(ok_dest.exists());
    assert_eq!(
        Sha256::digest(std::fs::read(&ok_dest).expect("read ok")).to_vec(),
        ok_hash
    );
    assert!(!mixed_dir.join("7301_20_broken.bin").exists());

    // 2. Total failure (0 completed, 1 failed) still propagates Err(EngineError)
    let total_err = engine
        .submit_download(
            DownloadOptions {
                dir: total_fail_dir.clone(),
                sources: vec!["https://t.me/c/7301/20".to_string()],
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("total failure must return Err(EngineError)");
    assert!(
        matches!(total_err, EngineError::NotFound(_)),
        "expected EngineError::NotFound, got {total_err:?}"
    );
    assert!(!total_fail_dir.join("7301_20_broken.bin").exists());

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn negative_topic_id_is_rejected_while_zero_preserves_omission_compat() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7601,
            access_hash: 760_111,
            title: "Topic Validation Forum".into(),
            username: Some("topicval7601".into()),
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
                id: 10,
                peer_id: 7601,
                grouped_id: None,
                text: "forum root msg".into(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
                file_ref: Vec::new(),
            },
            MockMessageExtras {
                has_media: false,
                ..Default::default()
            },
        )
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let sample_file = tmp.path().join("topic_test.txt");
    std::fs::write(&sample_file, b"payload").expect("write");

    for bad_topic in [-1, -42, i32::MIN] {
        let up_err = engine
            .submit_upload(
                UploadOptions {
                    paths: vec![sample_file.clone()],
                    chat: Some("topicval7601".into()),
                    topic_id: Some(bad_topic),
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect_err("negative topic_id on upload must fail");
        assert!(
            matches!(up_err, EngineError::InvalidInput(_)),
            "expected InvalidInput for upload topic_id={bad_topic}, got {up_err:?}"
        );

        let fwd_err = engine
            .submit_forward(
                ForwardOptions {
                    from: vec!["https://t.me/topicval7601/10".into()],
                    to: Some("topicval7601".into()),
                    topic_id: Some(bad_topic),
                    dry_run: true,
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect_err("negative topic_id on forward must fail");
        assert!(
            matches!(fwd_err, EngineError::InvalidInput(_)),
            "expected InvalidInput for forward topic_id={bad_topic}, got {fwd_err:?}"
        );

        let exp_err = engine
            .export_chat(
                ChatExportOptions {
                    chat: Some("topicval7601".into()),
                    export_type: ChatExportType::Last { count: 10 },
                    thread: Some(bad_topic),
                    all: true,
                    output: tmp.path().join("neg_topic_export.json"),
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect_err("negative thread on export_chat must fail");
        assert!(
            matches!(exp_err, EngineError::InvalidInput(_)),
            "expected InvalidInput for export_chat thread={bad_topic}, got {exp_err:?}"
        );
    }

    // Preserve Go-compat Some(0) -> None omission on forward and upload.
    let fwd_zero = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/topicval7601/10".into()],
                to: Some("topicval7601".into()),
                topic_id: Some(0),
                mode: ForwardMode::Direct,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("topic_id=Some(0) on forward preserves Go-compat omission");
    assert_eq!(fwd_zero.forwarded_count, 1);
    let recs = cluster.sent_records().await;
    assert_eq!(recs.len(), 1);
    assert!(!recs[0].has_reply_to, "topic_id=0 must omit ReplyTo");

    cluster.clear_sent_records().await;
    let up_zero_no_chat = engine
        .submit_upload(
            UploadOptions {
                paths: vec![sample_file],
                chat: None,
                topic_id: Some(0),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("topic_id=Some(0) with chat=None omits topic consistently");
    assert_eq!(up_zero_no_chat.uploaded.len(), 1);
    let up_recs = cluster.sent_records().await;
    assert_eq!(up_recs.len(), 1);
    assert!(!up_recs[0].has_reply_to);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
