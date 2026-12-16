use super::*;

#[tokio::test]
async fn oversized_event_channel_capacity_is_rejected_on_open() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let storage = StorageHandle::open(StorageOptions::in_data_dir(tmp.path()))
        .await
        .expect("storage");
    let secrets =
        SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let backend = Arc::new(InMemBackend::new(4096));
    let err = EngineHandle::open(
        EngineConfig {
            event_channel_capacity: usize::MAX,
            ..EngineConfig::default()
        },
        storage.clone(),
        secrets,
        backend.clone() as Arc<dyn MtprotoBackend>,
        backend as Arc<dyn MediaPool>,
    )
    .await
    .expect_err("oversized event channel must not panic");
    assert!(
        matches!(&err, EngineError::InvalidInput(msg) if msg.contains("event_channel_capacity")),
        "{err:?}"
    );
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn bounded_concurrency_pool_limits_and_app_config_hints() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(30)))
        .await;

    let app = AppConfig {
        limit: 2,
        threads: 4,
        pool_size: 3,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;
    let out_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    let hints = engine.pool().refresh_hints().await;
    assert_eq!(hints.small_queue_max_active_operations_count, 5);
    assert_eq!(hints.large_queue_max_active_operations_count, 2);
    assert_eq!(engine.pool().queue_limits(), (5, 2));

    let mut expected = Vec::new();
    let mut set = JoinSet::new();
    for i in 0..4u64 {
        let payload = MockTelegramCluster::deterministic_bytes(1024 * 1024, (0x10 + i) as u8);
        let loc = cluster.seed_file(2000 + i as i64, payload.clone()).await;
        expected.push((format!("f_{i}.bin"), payload));
        let eng = engine.clone();
        let dir = out_dir.clone();
        let cancel = engine.cancel_token();
        set.spawn(async move {
            eng.run_download(
                KernelDownloadRequest {
                    create_base_dir: false,
                    ..download_request(
                        dir,
                        MediaDescriptor {
                            file_name: Some(format!("f_{i}.bin")),
                            mime_type: Some("application/octet-stream".into()),
                            size: Some(1024 * 1024),
                            location: loc,
                            origin: OriginRef::Unknown,
                        },
                    )
                },
                cancel,
            )
            .await
        });
    }

    while let Some(res) = set.join_next().await {
        res.expect("join").expect("download ok");
    }

    for (name, payload) in expected {
        let disk_bytes = std::fs::read(out_dir.join(name)).expect("read out");
        assert_eq!(Sha256::digest(&disk_bytes), Sha256::digest(&payload));
    }

    let metrics = cluster.dc1_media.metrics().await;
    assert!(metrics.is_media_only);
    assert!(
        metrics.max_concurrent_connections <= 3,
        "pool_size=3 must cap concurrent TCP connections, got {}",
        metrics.max_concurrent_connections
    );
    assert!(metrics.distinct_session_ids.len() >= 2);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn home_dc_cooldown_defers_foreign_lane_discovery() {
    check_foreign_lane_during_home_wait(false, false).await;
}

#[tokio::test]
async fn home_dc_cooldown_defers_foreign_lane_authorization() {
    check_foreign_lane_during_home_wait(true, false).await;
}

#[tokio::test]
async fn home_dc_cooldown_allows_an_authorized_foreign_lane() {
    check_foreign_lane_during_home_wait(true, true).await;
}

async fn check_foreign_lane_during_home_wait(configured: bool, authorized: bool) {
    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend) = setup_engine_with_session(
        cluster.build_client_session(),
        &cluster,
        AppConfig::default(),
    )
    .await;
    if configured {
        backend.refresh_dc_config().await.expect("cached routes");
    }
    if authorized {
        drop(backend.acquire_lane(2).await.expect("ready lane"));
    }
    cluster
        .faults
        .update(|f| {
            f.constructor_flood_waits
                .insert(0x61e3_f854, vec![(60, false)]);
        })
        .await;
    engine.pool().refresh_hints().await;
    assert!(
        engine
            .pool_metrics()
            .await
            .active_cooldowns
            .iter()
            .any(|c| c.dc_id == Some(1))
    );
    cluster.clear_audit_log().await;
    let location = cluster
        .seed_file_on_dc(2721, vec![0x42; 4096], 2, None)
        .await;
    let req = download_request(
        tmp.path().join("data"),
        MediaDescriptor {
            file_name: Some("foreign.bin".into()),
            mime_type: None,
            size: Some(4096),
            location,
            origin: OriginRef::Unknown,
        },
    );
    let mut events = engine.subscribe();
    let cancel = CancelToken::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        let download = engine.run_download(req, cancel.clone());
        tokio::pin!(download);
        if authorized {
            download.await.expect("independent DC download");
            let file = std::fs::read(tmp.path().join("data/foreign.bin")).expect("foreign file");
            assert_eq!(file, vec![0x42; 4096]);
        } else {
            loop {
                tokio::select! {
                    biased;
                    ev = events.recv() => if matches!(ev.expect("event"), EngineEvent::RateLimitWait {
                        dc_id: Some(1), task_id: Some(_), ..
                    }) {
                        break;
                    },
                    res = &mut download => panic!("download finished during home DC cooldown: {res:?}"),
                }
            }
            cancel.cancel();
            let _ = download.await;
        }
    }).await.expect("download or cancellation completed");
    let log = cluster.audit_log().await;
    assert!(
        log.iter().all(|e| e.dc_id != 1),
        "unexpected home DC traffic: {log:?}"
    );
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn app_config_flood_defers_optional_probes_until_the_dc_is_ready() {
    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    cluster
        .faults
        .update(|faults| {
            faults
                .constructor_flood_waits
                .insert(0x61e3_f854, vec![(1, false)]);
        })
        .await;
    let calls = || async {
        cluster
            .dc1_primary
            .metrics()
            .await
            .request_log
            .iter()
            .filter(|e| e.constructor_id == 0x61e3_f854)
            .count()
    };
    let cancel = engine.cancel_token();
    let defaults = engine.pool().queue_limits();
    for _ in 0..2 {
        let slot = engine
            .pool()
            .acquire_task_slot(Some(1024), &cancel)
            .await
            .expect("default slot");
        drop(slot);
    }
    engine.pool().refresh_hints().await;
    assert_eq!(calls().await, 1, "optional probes repeated during the wait");
    assert_eq!(engine.pool().queue_limits(), defaults);
    assert!(
        engine
            .pool_metrics()
            .await
            .active_cooldowns
            .iter()
            .any(|c| c.dc_id == Some(1))
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !engine.pool_metrics().await.active_cooldowns.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("cooldown expired");
    drop(
        engine
            .pool()
            .acquire_task_slot(Some(1024), &cancel)
            .await
            .expect("retry"),
    );
    assert_eq!(calls().await, 2);
    assert_eq!(engine.pool().queue_limits(), (5, 2));
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn acquire_task_slot_lazily_queries_app_config_hints_once() {
    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    let before_calls = cluster
        .dc1_primary
        .metrics()
        .await
        .request_log
        .into_iter()
        .filter(|e| e.constructor_id == 0x61e3_f854)
        .count();
    assert_eq!(before_calls, 0);

    let cancel = engine.cancel_token();
    let _p1 = engine
        .pool()
        .acquire_task_slot(Some(1024), &cancel)
        .await
        .expect("acquire slot 1");
    let _p2 = engine
        .pool()
        .acquire_task_slot(Some(1024), &cancel)
        .await
        .expect("acquire slot 2");

    let after_calls = cluster
        .dc1_primary
        .metrics()
        .await
        .request_log
        .into_iter()
        .filter(|e| e.constructor_id == 0x61e3_f854)
        .count();
    assert_eq!(after_calls, 1);
    assert_eq!(engine.pool().queue_limits(), (5, 2));

    drop(_p1);
    drop(_p2);
    let _ = engine.shutdown().await;
    backend.shutdown().await;
}
