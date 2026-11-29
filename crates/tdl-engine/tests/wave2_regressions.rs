mod common;

use std::path::PathBuf;
use std::sync::Arc;

use common::{setup_engine, setup_engine_with_session, synthetic_mp4_bytes};
use sha2::{Digest as _, Sha256};
use tdl_core::{
    AppConfig, MediaDescriptor, Namespace, OriginRef, PeerIdKind, PeerRefData, TransferKind,
    TransferState,
};
use tdl_engine::{
    ChatExportOptions, ChatExportType, DownloadOptions, EngineError, ForwardMode, ForwardOptions,
    KernelDownloadRequest, UploadOptions,
};
use tdl_protocol::TdlSession;
use tdl_testkit::{MockChannelSpec, MockFileSeedOptions, MockMessageSpec, MockTelegramCluster};

#[tokio::test]
async fn foreign_dc_cdn_routes_hashes_via_media_lane_and_caches_ranges() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 200_111,
            title: "CDN Foreign DC".into(),
            username: Some("cdnforeign2001".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    // 2 MiB = 4 x 512 KiB chunks (16 x 128 KiB hash blocks) on foreign DC 2 with CDN redirect.
    // Cap initial CdnRedirect hashes to 8 blocks ([0, 1 MiB)) so chunk 2 (offset 1_048_576)
    // must invoke GetCdnFileHashes(1_048_576) on foreign DC 2 via MediaLanePool, while chunk 3
    // (offset 1_572_864) reuses the cached hashes without a second RPC.
    cluster
        .faults
        .update(|f| f.partial_cdn_hashes_max_blocks = Some(8))
        .await;
    let payload = MockTelegramCluster::deterministic_bytes(2_097_152, 0x4A);
    let loc = cluster
        .seed_file_with_options(
            8801,
            payload.clone(),
            MockFileSeedOptions {
                dc_id: Some(2),
                cdn_enabled: true,
                ..MockFileSeedOptions::default()
            },
        )
        .await;

    // Build a session where ONLY home DC 1 has a pre-existing auth key; DC 2 must be
    // dynamically authorized by MediaLanePool (export/importAuthorization), proving
    // GetCdnFileHashes is NOT sent via an unauthorized main_handle.invoke_in_dc(2).
    let mut base_snap = cluster.build_client_session().export_snapshot();
    for dc in &mut base_snap.dc_options {
        if dc.id != 1 {
            dc.auth_key_hex = None;
        }
    }
    let home_session = TdlSession::from_snapshot(base_snap);

    let app = AppConfig {
        threads: 1,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) =
        setup_engine_with_session(Arc::new(home_session), &cluster, app).await;
    let out_dir = tmp.path().join("cdn_out");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("foreign_cdn.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Message {
                        peer: PeerRefData {
                            id: 2001,
                            kind: PeerIdKind::Channel,
                            access_hash: Some(200_111),
                        },
                        message_id: 10,
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("foreign_cdn.bin"),
                create_base_dir: false,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("foreign DC CDN download must succeed via MediaLanePool");

    let disk = std::fs::read(out_dir.join("foreign_cdn.bin")).expect("read file");
    assert_eq!(Sha256::digest(&disk), Sha256::digest(&payload));

    let dc2_primary_hashes = cluster
        .dc2_primary
        .metrics()
        .await
        .get_cdn_file_hashes_offsets;
    assert_eq!(
        dc2_primary_hashes,
        vec![1_048_576],
        "GetCdnFileHashes must run on authorized dc2_primary and cache returned hashes across remaining chunks"
    );
    assert!(
        cluster
            .dc1_primary
            .metrics()
            .await
            .get_cdn_file_hashes_offsets
            .is_empty()
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn file_ref_refresh_rejects_mismatched_edited_document_without_splicing() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 200_111,
            title: "Edited Msg".into(),
            username: Some("edited2001".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let payload_a = MockTelegramCluster::deterministic_bytes(65_536, 0x11);
    let payload_b = MockTelegramCluster::deterministic_bytes(65_536, 0x99);
    let loc_a = cluster
        .seed_file_with_options(
            9101,
            payload_a.clone(),
            MockFileSeedOptions {
                file_ref: Some(vec![0xde, 0xad]),
                ref_expired: true,
                ..MockFileSeedOptions::default()
            },
        )
        .await;
    let _loc_b = cluster.seed_file(9102, payload_b).await;

    // Message 41 was edited so it now points to file_id 9102 instead of 9101.
    cluster
        .seed_message(MockMessageSpec {
            id: 41,
            peer_id: 2001,
            grouped_id: None,
            text: "replaced file".into(),
            file_id: 9102,
            file_name: "replacement.bin".into(),
            dc_id: 1,
            file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let out_dir = tmp.path().join("splice_guard");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    let err = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("original.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(payload_a.len() as u64),
                    location: loc_a,
                    origin: OriginRef::Message {
                        peer: PeerRefData {
                            id: 2001,
                            kind: PeerIdKind::Channel,
                            access_hash: Some(200_111),
                        },
                        message_id: 41,
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("original.bin"),
                create_base_dir: false,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("must reject mismatched document id on FILE_REFERENCE_EXPIRED");

    assert!(
        matches!(err, EngineError::NotFound(_)),
        "expected EngineError::NotFound, got {err:?}"
    );
    assert!(!out_dir.join("original.bin").exists());

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn batch_download_duplicate_template_and_missing_item_do_not_corrupt_or_abort() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 200_111,
            title: "Batch DL".into(),
            username: Some("batchdl2001".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let p1 = MockTelegramCluster::deterministic_bytes(32_768, 0x31);
    let p2 = MockTelegramCluster::deterministic_bytes(32_768, 0x32);
    cluster.seed_file(9201, p1.clone()).await;
    cluster.seed_file(9202, p2.clone()).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 51,
            peer_id: 2001,
            grouped_id: None,
            text: "m51".into(),
            file_id: 9201,
            file_name: "a.bin".into(),
            dc_id: 1,
            file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
        })
        .await;
    cluster
        .seed_message(MockMessageSpec {
            id: 52,
            peer_id: 2001,
            grouped_id: None,
            text: "m52".into(),
            file_id: 9202,
            file_name: "b.bin".into(),
            dc_id: 1,
            file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    // 1. Colliding fixed template path records per-item failure instead of racing on `.part`.
    let dup_dir = tmp.path().join("dup_out");
    let dup_summary = engine
        .submit_download(
            DownloadOptions {
                sources: vec![
                    "https://t.me/c/2001/51".into(),
                    "https://t.me/c/2001/52".into(),
                ],
                dir: dup_dir.clone(),
                template: "fixed_collision.bin".into(),
                ..DownloadOptions::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("submit_download collision batch");

    assert_eq!(dup_summary.completed.len(), 1);
    assert_eq!(dup_summary.failed.len(), 1);
    assert!(
        dup_summary.failed[0].1.contains("duplicate destination"),
        "unexpected failure reason: {}",
        dup_summary.failed[0].1
    );
    let saved = std::fs::read(dup_dir.join("fixed_collision.bin")).expect("saved file");
    assert_eq!(Sha256::digest(&saved), Sha256::digest(&p1));

    // 2. Mixed batch with inaccessible channel + deleted message does not abort valid sibling URL.
    let mix_dir = tmp.path().join("mix_out");
    let mix_summary = engine
        .submit_download(
            DownloadOptions {
                sources: vec![
                    "https://t.me/c/9999999/1".into(),
                    "https://t.me/c/2001/999".into(),
                    "https://t.me/c/2001/52".into(),
                ],
                dir: mix_dir.clone(),
                template: "{{ .FileName }}".into(),
                ..DownloadOptions::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("mixed batch must complete valid items");

    assert_eq!(mix_summary.completed.len(), 1);
    assert_eq!(mix_summary.failed.len(), 1);
    assert_eq!(mix_summary.skipped_deleted, 1);
    let saved_mix = std::fs::read(mix_dir.join("b.bin")).expect("b.bin");
    assert_eq!(Sha256::digest(&saved_mix), Sha256::digest(&p2));

    let dl_history = engine
        .query_history(&Namespace::default(), 10)
        .await
        .expect("query download history");
    assert_eq!(
        dl_history.len(),
        2,
        "each completed download must record exactly one transfer_history row"
    );
    assert!(
        dl_history
            .iter()
            .all(|h| h.kind == TransferKind::Download && h.final_state == TransferState::Completed)
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn grouped_video_album_upload_preserves_sound_and_records_history() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 200_111,
            title: "Album Up".into(),
            username: Some("albumup2001".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let src_dir = tmp.path().join("videos");
    std::fs::create_dir_all(&src_dir).expect("mkdir");
    let v1 = src_dir.join("clip1.mp4");
    let v2 = src_dir.join("clip2.mp4");
    std::fs::write(&v1, synthetic_mp4_bytes(1280, 720, 1000, 3000)).expect("write v1");
    std::fs::write(&v2, synthetic_mp4_bytes(1920, 1080, 1000, 5000)).expect("write v2");

    let summary = engine
        .submit_upload(
            UploadOptions {
                paths: vec![v1, v2],
                chat: Some("2001".into()),
                group: true,
                ..UploadOptions::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("grouped video upload");
    assert_eq!(summary.uploaded.len(), 2);

    let sent = cluster.sent_records().await;
    assert_eq!(sent.len(), 1, "grouped upload must emit one SendMultiMedia");
    assert!(
        !sent[0].nosound_video,
        "grouped album video upload must NOT set nosound_video = true"
    );

    let ns = Namespace::default();
    let history = engine.query_history(&ns, 10).await.expect("query_history");
    assert_eq!(history.len(), 2);
    assert!(history.iter().all(|h| h.kind == TransferKind::Upload));

    let tasks = engine
        .list_tasks(Some(&ns), Some(TransferState::Completed))
        .await
        .expect("list completed upload tasks");
    assert_eq!(tasks.len(), 2);
    for t in tasks {
        let kv = engine
            .storage()
            .get_app_metadata(&format!("upload_state:{}", t.id))
            .await
            .expect("get_app_metadata");
        assert_eq!(
            kv.as_deref(),
            Some("null"),
            "completed upload must clear upload_state metadata"
        );
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn forward_and_export_chat_avoid_get_dialogs_and_get_blocked_storm() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 200_111,
            title: "Src 2001".into(),
            username: Some("src2001".into()),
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
            title: "Dst 2002".into(),
            username: Some("dst2002".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let payload = MockTelegramCluster::deterministic_bytes(8192, 0x61);
    cluster.seed_file(9601, payload).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 61,
            peer_id: 2001,
            grouped_id: None,
            text: "forward me".into(),
            file_id: 9601,
            file_name: "doc.bin".into(),
            dc_id: 1,
            file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
        })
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
