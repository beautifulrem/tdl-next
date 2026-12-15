use super::*;

#[tokio::test]
async fn a_legacy_staging_name_cannot_consume_another_downloads_output() {
    let cluster = MockTelegramCluster::start().await;
    let original = cluster.seed_file(5105, vec![5; 8192]).await;
    let replacement = cluster.seed_file(5106, vec![6; 4096]).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let dir = std::fs::canonicalize(tmp.path()).expect("canonical path");
    for action in ["resume", "restart", "cancel"] {
        let mut old = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
        let name = format!("{action}.bin");
        let part = format!("{name}.part");
        let mut req = download_request_for_file(
            Some(old.id),
            dir.clone(),
            &name,
            8192,
            original.clone(),
            true,
            true,
        );
        req.restart = action == "restart";
        old.destination = Some(dir.join(&name));
        old.staging_path = Some(dir.join(&part));
        old.media = Some(req.media.clone());
        old.state = TransferState::Paused;
        old.bitmap.mark_range_done(0, 4096);
        engine
            .storage()
            .upsert_task_with_crc(
                &old,
                Some(tdl_storage::compute_part_header_crc32(&[5; 4096])),
            )
            .await
            .expect("old download without its partial file");

        let other = download_request_for_file(
            None,
            dir.clone(),
            &part,
            4096,
            replacement.clone(),
            false,
            true,
        );
        engine
            .run_download(other, engine.cancel_token())
            .await
            .expect("publish .part as a final file");
        if action == "cancel" {
            engine.cancel_task(old.id).await.expect("cancel old task");
        } else {
            let done = engine
                .run_download(req, engine.cancel_token())
                .await
                .expect("resume separately");
            assert_eq!(done.resumed_bytes, 0);
            assert_eq!(
                std::fs::read(done.destination).expect("old output"),
                vec![5; 8192]
            );
        }
        assert_eq!(
            std::fs::read(dir.join(&part)).expect("keep other output"),
            vec![6; 4096]
        );
    }
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn paused_download_resumes_the_legacy_staging_name() {
    legacy_partial(false, LegacyPartial::Owned).await;
}

#[tokio::test]
async fn restart_retires_a_legacy_partial_without_reusing_any_bytes() {
    legacy_partial(true, LegacyPartial::Owned).await;
}

#[tokio::test]
async fn a_replacement_at_the_legacy_staging_name_is_preserved() {
    legacy_partial(true, LegacyPartial::Replaced).await;
    legacy_partial(false, LegacyPartial::Replaced).await;
}

#[tokio::test]
async fn a_shared_legacy_partial_is_preserved() {
    legacy_partial(false, LegacyPartial::Shared).await;
    legacy_partial(true, LegacyPartial::Shared).await;
}

#[tokio::test]
async fn a_legacy_partial_with_only_tail_progress_cannot_identify_a_replacement() {
    legacy_partial(false, LegacyPartial::TailOnly).await;
}

#[tokio::test]
async fn cancel_only_removes_the_recorded_legacy_partial() {
    let tmp = tempdir().expect("tempdir");
    let engine = open_engine(
        tmp.path(),
        EngineConfig::default(),
        &Arc::new(InMemBackend::new(8192)),
    )
    .await;
    for (replaced, reconcile, recorded) in [
        (true, false, true),
        (true, true, true),
        (false, true, true),
        (false, false, false),
    ] {
        let name = format!("legacy-{replaced}-{reconcile}-{recorded}");
        let part = tmp.path().join(format!("{name}.part"));
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
        task.destination = Some(tmp.path().join(name));
        task.staging_path = Some(part.clone());
        task.state = TransferState::Paused;
        let crc = recorded.then(|| {
            task.bitmap.mark_range_done(0, 4096);
            tdl_storage::compute_part_header_crc32(&[5; 4096])
        });
        engine
            .storage()
            .upsert_task_with_crc(&task, crc)
            .await
            .expect("old task");
        std::fs::write(&part, [if replaced { 6 } else { 5 }; 4096]).expect("partial");
        if reconcile {
            let report = engine.reconcile_on_startup().await.expect("reconcile");
            assert_eq!(report.bitmaps_reset.contains(&task.id), replaced);
        }
        engine.cancel_task(task.id).await.expect("cancel");
        assert_eq!(
            part.exists(),
            replaced || !recorded,
            "replacement={replaced}, recorded={recorded}"
        );
    }
    engine.shutdown().await.expect("shutdown");
}

#[derive(PartialEq, Eq)]
enum LegacyPartial {
    Owned,
    Replaced,
    Shared,
    TailOnly,
}

async fn legacy_partial(restart: bool, partial: LegacyPartial) {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x5C);
    let loc = cluster.seed_file(5103, payload.clone()).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mut task = TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        payload.len() as u64,
        100,
    );
    let mut req = download_request_for_file(
        Some(task.id),
        tmp.path().to_path_buf(),
        "legacy.bin",
        payload.len() as u64,
        loc,
        true,
        true,
    );
    let legacy_part = std::fs::canonicalize(tmp.path())
        .expect("canonical tempdir")
        .join("legacy.bin.part");
    req.restart = restart;
    let prefix = &payload[..512 * 1024];
    std::fs::write(&legacy_part, prefix).expect("stage legacy prefix");
    task.media = Some(req.media.clone());
    task.destination = Some(tmp.path().join("legacy.bin"));
    task.staging_path = Some(legacy_part.clone());
    task.state = TransferState::Paused;
    let crc = if partial == LegacyPartial::TailOnly {
        let offset = payload.len() - prefix.len();
        task.bitmap
            .mark_range_done(offset as u64, prefix.len() as u64);
        std::fs::write(&legacy_part, vec![0x12; payload.len()]).expect("replace tail");
        None
    } else {
        task.bitmap.mark_range_done(0, prefix.len() as u64);
        Some(tdl_storage::compute_part_header_crc32(prefix))
    };
    engine
        .storage()
        .upsert_task_with_crc(&task, crc)
        .await
        .expect("seed legacy paused download");
    if partial == LegacyPartial::Replaced {
        std::fs::write(&legacy_part, vec![0x12; prefix.len()]).expect("replace old partial");
    } else if partial == LegacyPartial::Shared {
        let mut other = task.clone();
        other.id = TransferId::new();
        engine
            .storage()
            .upsert_task(&other)
            .await
            .expect("other partial owner");
    }

    let result = engine
        .run_download(req, engine.cancel_token())
        .await
        .expect("resume legacy download");
    assert_eq!(
        result.resumed_bytes,
        if !restart && partial == LegacyPartial::Owned {
            prefix.len() as u64
        } else {
            0
        }
    );
    assert_eq!(
        Sha256::digest(std::fs::read(&result.destination).expect("read file")),
        Sha256::digest(&payload)
    );
    if partial == LegacyPartial::Replaced {
        assert_eq!(
            std::fs::read(legacy_part).expect("replacement"),
            vec![0x12; prefix.len()]
        );
    } else if partial == LegacyPartial::Shared {
        assert_eq!(std::fs::read(legacy_part).expect("shared partial"), prefix);
    } else if partial == LegacyPartial::TailOnly {
        let bytes = std::fs::read(legacy_part).expect("replacement");
        assert!(bytes.len() == payload.len() && bytes.iter().all(|byte| *byte == 0x12));
    } else {
        assert!(
            !legacy_part.exists(),
            "legacy staging file must be finalized"
        );
    }
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
