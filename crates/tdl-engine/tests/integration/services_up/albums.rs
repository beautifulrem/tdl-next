use super::*;
use std::path::{Path, PathBuf};
use tdl_core::{Namespace, TransferKind, TransferState};

async fn upload_target() -> MockTelegramCluster {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            forum: true,
            ..MockChannelSpec::megagroup(3001, 300_111, "Upload Target", Some("upchan"))
        })
        .await;
    cluster
}

#[tokio::test]
async fn video_and_thumbnail_are_only_removed_after_confirmed_delivery() {
    let cluster = upload_target().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let src_dir = tmp.path().join("up_src");
    std::fs::create_dir_all(&src_dir).expect("mkdir");

    // A topic requires a target chat.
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

    // Reject an invalid thumbnail before sending anything.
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

    // A failed delivery must keep both inputs.
    std::fs::write(&thumb_path, minimal_jpeg_bytes()).expect("test");
    cluster
        .faults
        .update(|f| f.chat_write_forbidden = true)
        .await;
    let mut upload = UploadOptions {
        paths: vec![clip_path.clone()],
        chat: Some("upchan".into()),
        topic_id: Some(7),
        remove: true,
        ..Default::default()
    };
    let rm_fail = engine
        .submit_upload(upload.clone(), engine.cancel_token())
        .await;
    assert!(matches!(rm_fail, Err(EngineError::PermissionDenied(_))));
    assert!(clip_path.exists(), "must preserve media on send failure");
    assert!(thumb_path.exists(), "must preserve .thumb on send failure");
    cluster
        .faults
        .update(|f| f.chat_write_forbidden = false)
        .await;
    upload.caption = Some("<b>clip</b> - video/mp4".into());
    let up_ok = engine
        .submit_upload(upload, engine.cancel_token())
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
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn eleven_photos_split_into_two_batches_and_retry_skips_all_items() {
    let cluster = upload_target().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let album_dir = tmp.path().join("album11");
    std::fs::create_dir_all(&album_dir).expect("test");
    for i in 1..=11 {
        std::fs::write(
            album_dir.join(format!("img_{i:02}.png")),
            minimal_png_bytes(),
        )
        .expect("test");
    }
    let opts = UploadOptions {
        paths: vec![album_dir],
        chat: Some("upchan".into()),
        caption: Some("album caption".into()),
        photo: true,
        group: true,
        ..Default::default()
    };
    let alb_res = engine
        .submit_upload(opts.clone(), engine.cancel_token())
        .await
        .expect("11-item album");
    assert_eq!(alb_res.uploaded.len(), 11);
    let recs = cluster.sent_records().await;
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].album_captions.len(), 10);
    assert_eq!(recs[0].album_captions[0], "album caption");
    assert!(recs[0].album_captions[1..].iter().all(|c| c.is_empty()));
    assert_eq!(recs[1].message.as_deref(), Some("album caption"));
    let idem_res = engine
        .submit_upload(opts, engine.cancel_token())
        .await
        .expect("idempotent skip");
    assert_eq!(idem_res.skipped_idempotent, 11);
    assert_eq!(cluster.sent_records().await.len(), 2);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

fn shared_thumbnail(dir: &Path, stem: &str, data: &[u8]) -> (UploadOptions, [PathBuf; 3]) {
    std::fs::create_dir_all(dir).expect("mkdir");
    let bin = dir.join(format!("{stem}.bin"));
    let mp4 = dir.join(format!("{stem}.mp4"));
    let thumb = dir.join(format!("{stem}.thumb"));
    std::fs::write(&bin, data).expect("write bin");
    std::fs::write(&mp4, synthetic_mp4_bytes(640, 360, 1000, 2000)).expect("write mp4");
    std::fs::write(&thumb, minimal_jpeg_bytes()).expect("write thumb");
    let opts = UploadOptions {
        paths: vec![dir.to_owned()],
        chat: Some("upok7401".into()),
        remove: true,
        ..Default::default()
    };
    (opts, [bin, mp4, thumb])
}

async fn shared_target() -> MockTelegramCluster {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::megagroup(
            7401,
            740_111,
            "Up OK",
            Some("upok7401"),
        ))
        .await;
    cluster
}

#[tokio::test]
async fn shared_thumbnail_survives_failure_of_the_second_batch_until_retry() {
    let cluster = shared_target().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let (opts, [a_bin, a_mp4, a_thumb]) =
        shared_thumbnail(&tmp.path().join("shared_fail"), "a", b"binary payload");
    cluster
        .faults
        .update(|f| {
            f.generic_rules.push(GenericFaultRule {
                code: 0,
                message: String::new(),
                ..GenericFaultRule::new("messages.sendMedia", GenericFaultAction::Pass)
            });
            f.generic_rules.push(GenericFaultRule {
                code: 403,
                message: "CHAT_WRITE_FORBIDDEN".to_string(),
                ..GenericFaultRule::new("messages.sendMedia", GenericFaultAction::RpcError)
            });
        })
        .await;
    let fail_res = engine
        .submit_upload(opts.clone(), engine.cancel_token())
        .await;
    let Err(EngineError::PartialUpload { source, summary }) = fail_res else {
        panic!("expected a partial upload, got {fail_res:?}");
    };
    assert!(matches!(*source, EngineError::PermissionDenied(_)));
    assert_eq!(summary.uploaded.len(), 1);
    assert_eq!(summary.uploaded[0].source_path, a_bin);
    assert_eq!(summary.removed_files, std::slice::from_ref(&a_bin));
    assert!(!a_bin.exists(), "confirmed batch 1 source a.bin removed");
    assert!(a_mp4.exists(), "failed batch 2 source a.mp4 preserved");
    assert!(
        a_thumb.exists(),
        "shared a.thumb MUST be preserved when batch 2 fails"
    );

    // Retry without --restart (FIFO rules already consumed): batch 2 uploads a.mp4+a.thumb and deletes both!
    let retry_ok = engine
        .submit_upload(opts, engine.cancel_token())
        .await
        .expect("retry succeeds");
    assert_eq!(retry_ok.skipped_idempotent, 0);
    assert_eq!(retry_ok.uploaded.len(), 1);
    assert!(!a_mp4.exists());
    assert!(!a_thumb.exists());
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn shared_thumbnail_is_previewed_once_and_removed_after_both_batches() {
    let cluster = shared_target().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let (opts, [b_bin, b_mp4, b_thumb]) =
        shared_thumbnail(&tmp.path().join("shared_ok"), "b", b"binary payload 2");
    let (preview_items, preview_summary) = engine
        .preview_upload(opts.clone(), engine.cancel_token())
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
        .submit_upload(opts, engine.cancel_token())
        .await
        .expect("both batches sharing thumb succeed");
    assert_eq!(ok_res.uploaded.len(), 2);
    assert!(!b_bin.exists());
    assert!(!b_mp4.exists());
    assert!(!b_thumb.exists());
    let recs = cluster.sent_records().await;
    assert_eq!(recs.len(), 2);
    assert!(recs[0].has_thumb && recs[1].has_thumb);
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn upload_rejects_changed_second_group_member_before_send() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let (tmp, engine, backend) = setup_engine(&cluster, crate::common::single_worker()).await;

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
async fn grouped_video_album_upload_preserves_sound_and_records_history() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            200_111,
            "Album Up",
            Some("albumup2001"),
        ))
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
    let history = engine
        .storage()
        .query_history(&ns, 10)
        .await
        .expect("query_history");
    assert_eq!(history.len(), 2);
    assert!(history.iter().all(|h| h.kind == TransferKind::Upload));

    let tasks = engine
        .storage()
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
            kv, None,
            "completed upload must drop its upload_state metadata"
        );
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
