use super::*;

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
async fn saturated_large_queue_does_not_block_a_later_small_download() {
    use std::sync::Arc;
    use tdl_core::{BIG_FILE_THRESHOLD, PeerIdKind, PeerRefData};
    use tdl_engine::EngineConfig;
    use tdl_testkit::InMemBackend;

    let tmp = tempfile::tempdir().expect("tempdir");
    let state = tmp.path().join("state");
    let mut backend = InMemBackend::new(4096);
    let peer = PeerRefData {
        id: 7401,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };
    let large = BIG_FILE_THRESHOLD + 4096;
    for id in 1..=4 {
        let size = if id == 4 { 4096 } else { large };
        backend.seed_message(
            peer.clone(),
            id,
            i64::from(id),
            size,
            &format!("item-{id}.bin"),
        );
    }
    let config = EngineConfig::from_app_config(AppConfig {
        data_dir: state.clone(),
        limit: 3,
        threads: 1,
        ..Default::default()
    })
    .expect("config");
    let engine = crate::common::open_engine(&state, config, &Arc::new(backend)).await;
    let token = engine.cancel_token();
    let first = engine
        .pool()
        .acquire_task_slot(Some(large), &token)
        .await
        .expect("first large");
    let second = engine
        .pool()
        .acquire_task_slot(Some(large), &token)
        .await
        .expect("second large");
    let out = tmp.path().join("batch");
    let opts = DownloadOptions {
        dir: out.clone(),
        template: "{{ .FileName }}".into(),
        sources: (1..=4)
            .map(|id| format!("https://t.me/c/7401/{id}"))
            .collect(),
        ..Default::default()
    };
    let mut rx = engine.subscribe();
    let stop = token.child_token();
    let batch = tokio::spawn({
        let engine = engine.clone();
        let cancel = stop.clone();
        async move { engine.submit_download(opts, cancel).await }
    });
    let completed = tokio::time::timeout(Duration::from_secs(4), async {
        while let Ok(event) = rx.recv().await {
            if matches!(
                event,
                EngineEvent::TaskStateChanged {
                    to: TransferState::Completed,
                    ..
                }
            ) {
                return;
            }
        }
    })
    .await;
    stop.cancel();
    let result = batch.await.expect("join");
    drop((first, second));
    completed.expect("the free slot must be used before either large transfer finishes");
    assert_eq!(
        std::fs::metadata(out.join("item-4.bin"))
            .expect("small file")
            .len(),
        4096
    );
    assert!(matches!(result, Err(EngineError::Canceled)));
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stopping_a_batch_pauses_every_running_item() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7401,
            access_hash: 740_111,
            title: "Batch Pause".into(),
            username: Some("batchpause".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    for i in 1..=8i32 {
        let file_id = 74_000 + i64::from(i);
        cluster
            .seed_file(
                file_id,
                MockTelegramCluster::deterministic_bytes(4 * 1024 * 1024, i as u8),
            )
            .await;
        cluster
            .seed_message(MockMessageSpec {
                id: i,
                peer_id: 7401,
                grouped_id: None,
                text: format!("item {i}"),
                file_id,
                file_name: format!("item_{i}.bin"),
                dc_id: 1,
            })
            .await;
    }
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(100)))
        .await;
    let app = AppConfig {
        limit: 4,
        threads: 1,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;

    // Pausing one item stops the batch; canceling the caller's token does too.
    for (first, pause_one) in [(1, true), (5, false)] {
        let mut rx = engine.subscribe();
        let eng = engine.clone();
        let dir = tmp.path().join("batch");
        let sources = (first..first + 4)
            .map(|i| format!("https://t.me/c/7401/{i}"))
            .collect();
        let caller = engine.cancel_token().child_token();
        let batch_cancel = caller.clone();
        let batch = tokio::spawn(async move {
            eng.submit_download(
                DownloadOptions {
                    dir,
                    sources,
                    ..Default::default()
                },
                batch_cancel,
            )
            .await
        });
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        while ids.len() < 4 {
            if let EngineEvent::TransferProgress(p) = rx.recv().await.expect("event")
                && seen.insert(p.task_id)
            {
                ids.push(p.task_id);
            }
        }

        // Every item is mid-transfer here.
        if pause_one {
            engine.pause_task(ids[0]).await.expect("pause one item");
        } else {
            caller.cancel();
        }
        let res = batch.await.expect("join batch");
        assert!(matches!(res, Err(EngineError::Canceled)), "got {res:?}");
        for id in &ids {
            let task = engine.get_task(*id).await.expect("get").expect("task row");
            assert_eq!(task.state, TransferState::Paused, "task {id}");
        }
        // No item is left registered as running, so canceling reaches the stored row.
        for id in &ids {
            engine.cancel_task(*id).await.expect("cancel");
            let task = engine.get_task(*id).await.expect("get").expect("task row");
            assert_eq!(task.state, TransferState::Canceled, "task {id}");
        }
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
