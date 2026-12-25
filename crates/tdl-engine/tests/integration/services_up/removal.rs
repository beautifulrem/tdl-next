use super::*;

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
async fn up_leaves_an_interrupted_removal_outside_the_allowed_dirs_alone() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let files = tempfile::tempdir().expect("tempdir");
    let dir = files.path().canonicalize().expect("canonical base");
    let (inside, outside) = (dir.join("in"), dir.join("out"));
    #[cfg_attr(not(unix), expect(unused_mut))]
    let mut folders = vec![(inside.clone(), true), (outside.clone(), false)];
    for (folder, _) in &folders {
        std::fs::create_dir(folder).expect("create dir");
    }
    #[cfg(unix)]
    {
        // Recorded as a folder inside the list, which now leads outside.
        let (alias, target) = (inside.join("alias"), dir.join("target"));
        std::fs::create_dir(&target).expect("create dir");
        std::os::unix::fs::symlink(&target, &alias).expect("symlink");
        folders.push((alias, false));
    }
    let app = AppConfig {
        allowed_dirs: Some(vec![inside.clone()]),
        ..AppConfig::default()
    };
    let (_tmp, engine, backend) = setup_engine(&cluster, app).await;
    for (folder, _) in &folders {
        // The file changed after it was sent, so finishing the removal puts it back.
        let quarantine = folder.join(".tdln-rm-0123456789abcdef0123456789abcdef.tmp");
        std::fs::write(&quarantine, b"changed").expect("quarantine");
        let journal = serde_json::json!({
            "source": tdl_storage::encode_path(&folder.join("sent.bin")),
            "quarantine": tdl_storage::encode_path(&quarantine),
            "identity": {"os": null, "size": 4, "mtime_secs": 1, "mtime_subsec_nanos": 0}
        });
        let key = format!("upload_rm_recovery:{}", folder.display());
        engine
            .storage()
            .save_app_metadata(&key, &journal.to_string(), 1)
            .await
            .expect("seed journal");
    }
    let note = inside.join("note.bin");
    std::fs::write(&note, b"payload").expect("write source");

    let options = UploadOptions {
        paths: vec![note],
        ..Default::default()
    };
    engine
        .submit_upload(options, engine.cancel_token())
        .await
        .expect("upload from an allowed folder");
    for (folder, finished) in folders {
        let key = format!("upload_rm_recovery:{}", folder.display());
        let journal = engine.storage().get_app_metadata(&key).await;
        let state = (
            folder.join("sent.bin").exists(),
            journal.expect("journal").is_none(),
        );
        assert_eq!(state, (finished, finished), "{}", folder.display());
    }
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
        .seed_channel(MockChannelSpec::megagroup(
            7601,
            760_111,
            "Up Skip",
            Some("upskip7601"),
        ))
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
async fn photo_upload_with_rm_ignores_and_preserves_sibling_thumb() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            5201,
            6201,
            "Photo Thumb Channel",
            Some("photothumb"),
        ))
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
