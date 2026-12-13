use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, MediaDescriptor, OriginRef};
use tdl_engine::{
    CancelToken, EngineConfig, EngineError, EngineEvent, EngineHandle, KernelDownloadRequest,
};
use tdl_protocol::{MediaPool, MtprotoBackend};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{InMemBackend, MockTelegramCluster};
use tokio::task::JoinSet;

use crate::common::{download_request, setup_engine, setup_engine_with_session};

/// Waits until DC 1 has recorded `account.finishTakeoutSession` for takeout session `id`.
async fn wait_for_takeout_finish(cluster: &MockTelegramCluster, id: i64) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let log = cluster.dc1_primary.metrics().await.request_log;
            if log
                .iter()
                .any(|r| r.constructor_id == 0x1d26_52ee && r.takeout_id == Some(id))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("finishTakeoutSession for takeout {id} never reached DC 1"));
}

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
async fn takeout_single_flight_init_delay_and_drop_cleanup() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .faults
        .update(|f| f.next_takeout_init_delay = Some(1))
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mut rx = engine.subscribe();

    // Test cooperative TAKEOUT_INIT_DELAY retry + RAII Drop cleanup.
    let dropped_id = {
        let lease = engine
            .acquire_takeout(Default::default(), &engine.cancel_token())
            .await
            .expect("acquire takeout after delay");
        assert!(lease.id().0 >= 9000);
        // Drop lease without calling finish() -> spawns finish_takeout(false).
        lease.id()
    };

    wait_for_takeout_finish(&cluster, dropped_id.0).await;
    let log = cluster.dc1_primary.metrics().await.request_log;
    assert!(
        log.iter().any(|r| r.constructor_id == 0x8ef3_eab0),
        "acquire_takeout must invoke account.initTakeoutSession"
    );
    // Verify finishTakeoutSession (0x1d2652ee) was sent by Drop!
    assert!(
        log.iter().any(|r| r.constructor_id == 0x1d26_52ee),
        "Drop must invoke account.finishTakeoutSession"
    );

    let mut saw_delay_event = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            EngineEvent::RateLimitWait {
                kind: tdl_engine::RateLimitKind::TakeoutInitDelay,
                ..
            }
        ) {
            saw_delay_event = true;
        }
    }
    assert!(saw_delay_event);

    // Test cancellation during TAKEOUT_INIT_DELAY.
    cluster
        .faults
        .update(|f| f.next_takeout_init_delay = Some(30))
        .await;
    let mut delay_rx = engine.subscribe();
    let cancel = CancelToken::new();
    let c2 = cancel.clone();
    let cancel_watcher = tokio::spawn(async move {
        while let Ok(ev) = delay_rx.recv().await {
            if matches!(
                ev,
                EngineEvent::RateLimitWait {
                    kind: tdl_engine::RateLimitKind::TakeoutInitDelay,
                    ..
                }
            ) {
                c2.cancel();
                return true;
            }
        }
        false
    });
    let err = engine
        .acquire_takeout(Default::default(), &cancel)
        .await
        .expect_err("cancel during takeout delay");
    assert!(err.is_canceled());
    assert!(
        cancel_watcher.await.expect("join cancel watcher"),
        "expected TakeoutInitDelay event before canceling"
    );

    // Also test concurrent TakeoutManager::acquire single-flight (only 1 initTakeoutSession).
    let mgr = Arc::new(tdl_engine::TakeoutManager::new(
        Arc::clone(engine.backend()),
        Default::default(),
        tdl_engine::EngineEventBus::new(32, Duration::ZERO),
    ));
    let mut leases = Vec::new();
    let mut set = JoinSet::new();
    for _ in 0..4 {
        let m = Arc::clone(&mgr);
        let c = engine.cancel_token();
        set.spawn(async move { m.acquire(&c).await });
    }
    while let Some(res) = set.join_next().await {
        leases.push(res.expect("join").expect("lease"));
    }
    let first_id = leases[0].id();
    assert!(leases.iter().all(|l| l.id() == first_id));
    drop(leases);
    wait_for_takeout_finish(&cluster, first_id.0).await;

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn takeout_concurrent_drop_and_finish_never_skips_finish_rpc() {
    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    for iter in 0..30usize {
        let prev_finish_count = cluster
            .dc1_primary
            .metrics()
            .await
            .request_log
            .iter()
            .filter(|r| r.constructor_id == 0x1d26_52ee)
            .count();

        let mgr = Arc::new(tdl_engine::TakeoutManager::new(
            Arc::clone(engine.backend()),
            Default::default(),
            tdl_engine::EngineEventBus::new(32, Duration::ZERO),
        ));
        let lease = Arc::new(
            mgr.acquire(&engine.cancel_token())
                .await
                .expect("acquire takeout"),
        );

        let mut workers = JoinSet::new();
        for _ in 0..4 {
            let l = Arc::clone(&lease);
            workers.spawn(async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                drop(l);
            });
        }
        drop(lease);

        // Simultaneously abort worker tasks (triggering TakeoutLease::drop on worker threads)
        // and call TakeoutManager::finish(false). Must NEVER return before finishTakeoutSession completes.
        workers.abort_all();
        drop(workers);
        mgr.finish(false).await.expect("mgr.finish");

        // Zero sleep! finishTakeoutSession (0x1d2652ee) MUST already be recorded on DC1.
        let new_finish_count = cluster
            .dc1_primary
            .metrics()
            .await
            .request_log
            .iter()
            .filter(|r| r.constructor_id == 0x1d26_52ee)
            .count();
        assert_eq!(
            new_finish_count,
            prev_finish_count + 1,
            "iter {iter}: finishTakeoutSession must be completed before TakeoutManager::finish returns"
        );
    }

    // Also verify cancelling TakeoutLease::finish mid-flight still lets TakeoutManager::finish await it.
    for iter in 0..10usize {
        let prev_finish_count = cluster
            .dc1_primary
            .metrics()
            .await
            .request_log
            .iter()
            .filter(|r| r.constructor_id == 0x1d26_52ee)
            .count();

        let mgr = Arc::new(tdl_engine::TakeoutManager::new(
            Arc::clone(engine.backend()),
            Default::default(),
            tdl_engine::EngineEventBus::new(32, Duration::ZERO),
        ));
        let lease = mgr
            .acquire(&engine.cancel_token())
            .await
            .expect("acquire takeout");

        // Poll lease.finish(true) once and immediately drop the future, then call mgr.finish(false).
        let finish_fut = lease.finish(true);
        let _ = tokio::time::timeout(Duration::from_nanos(1), finish_fut).await;
        mgr.finish(false)
            .await
            .expect("mgr.finish after aborted lease.finish");

        let new_finish_count = cluster
            .dc1_primary
            .metrics()
            .await
            .request_log
            .iter()
            .filter(|r| r.constructor_id == 0x1d26_52ee)
            .count();
        assert_eq!(
            new_finish_count,
            prev_finish_count + 1,
            "aborted lease.finish iter {iter}: finishTakeoutSession must be completed"
        );
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn acquire_takeout_lease_stays_alive_during_download_until_finish_or_drop() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(131_072, 0x21);
    let loc = cluster.seed_file(9100, payload.clone()).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let out_dir = tmp.path().join("takeout_dl");

    let lease = Arc::new(
        engine
            .acquire_takeout(Default::default(), &engine.cancel_token())
            .await
            .expect("acquire takeout"),
    );
    let tid = lease.id();

    // While lease is alive, finishTakeoutSession (0x1d2652ee) MUST NOT have been called!
    tokio::time::sleep(Duration::from_millis(50)).await;
    let pre_log = cluster.dc1_primary.metrics().await.request_log;
    assert_eq!(
        pre_log
            .iter()
            .filter(|r| r.constructor_id == 0x1d26_52ee)
            .count(),
        0,
        "finishTakeoutSession must not fire while TakeoutLease is alive"
    );

    let res = engine
        .run_download(
            KernelDownloadRequest {
                takeout: Some(Arc::clone(&lease)),
                ..download_request(
                    out_dir,
                    MediaDescriptor {
                        file_name: Some("takeout.bin".into()),
                        mime_type: None,
                        size: Some(payload.len() as u64),
                        location: loc,
                        origin: OriginRef::Unknown,
                    },
                )
            },
            engine.cancel_token(),
        )
        .await
        .expect("takeout download");
    assert_eq!(std::fs::read(&res.destination).expect("read"), payload);

    // Still 0 finishTakeoutSession calls while caller holds `lease`, and upload.getFile used `tid`!
    let mid_primary = cluster.dc1_primary.metrics().await.request_log;
    assert_eq!(
        mid_primary
            .iter()
            .filter(|r| r.constructor_id == 0x1d26_52ee)
            .count(),
        0
    );
    let media_log = cluster.dc1_media.metrics().await.request_log;
    assert!(
        media_log.iter().any(|r| r.takeout_id == Some(tid.0)),
        "upload.getFile must execute inside invokeWithTakeout({})",
        tid.0
    );

    // Explicit TakeoutLease::finish fires finishTakeoutSession once (no mem::forget leak).
    Arc::try_unwrap(lease)
        .expect("sole owner of lease")
        .finish(true)
        .await
        .expect("finish takeout");
    let post_primary = cluster.dc1_primary.metrics().await.request_log;
    assert_eq!(
        post_primary
            .iter()
            .filter(|r| r.constructor_id == 0x1d26_52ee)
            .count(),
        1,
        "finishTakeoutSession must fire exactly once on explicit finish"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn takeout_manager_concurrent_reuse_no_resurrection_and_cancel_regression() {
    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    let cfg_default = tdl_protocol::TakeoutConfig::default();
    let cfg_no_files = tdl_protocol::TakeoutConfig {
        files: false,
        ..Default::default()
    };

    // 1. Concurrent callers with matching TakeoutConfig share a single session.
    let mut set = JoinSet::new();
    for _ in 0..4 {
        let eng = engine.clone();
        let cfg = cfg_default.clone();
        let c = engine.cancel_token();
        set.spawn(async move { eng.acquire_takeout(cfg, &c).await });
    }
    let mut leases = Vec::new();
    while let Some(res) = set.join_next().await {
        leases.push(res.expect("join").expect("acquire"));
    }
    let shared_id = leases[0].id();
    assert!(leases.iter().all(|l| l.id() == shared_id));

    let count_takeout_rpcs = |log: &[tdl_testkit::MockRequestRecord]| -> (usize, usize) {
        let inits = log
            .iter()
            .filter(|r| r.constructor_id == 0x8ef3_eab0)
            .count();
        let finishes = log
            .iter()
            .filter(|r| r.constructor_id == 0x1d26_52ee)
            .count();
        (inits, finishes)
    };

    let (inits, finishes) = count_takeout_rpcs(&cluster.dc1_primary.metrics().await.request_log);
    assert_eq!((inits, finishes), (1, 0));

    // Drop/finish 3 of 4 shared leases -> session remains alive while 4th lease is active.
    let l4 = leases.pop().expect("l4");
    leases.pop().expect("l3").finish(true).await.expect("f3");
    leases.pop().expect("l2").finish(true).await.expect("f2");
    drop(leases.pop().expect("l1"));
    tokio::time::sleep(Duration::from_millis(30)).await;
    let (inits, finishes) = count_takeout_rpcs(&cluster.dc1_primary.metrics().await.request_log);
    assert_eq!(
        (inits, finishes),
        (1, 0),
        "session must stay open while last shared lease l4 is still active"
    );

    // Different TakeoutConfig opens an independent session without closing l4.
    let l_other = engine
        .acquire_takeout(cfg_no_files, &engine.cancel_token())
        .await
        .expect("acquire other config");
    assert_ne!(l_other.id(), shared_id);
    let (inits, finishes) = count_takeout_rpcs(&cluster.dc1_primary.metrics().await.request_log);
    assert_eq!((inits, finishes), (2, 0));

    // Finishing l4 closes only the default-config session; dropping l_other closes the second.
    l4.finish(true).await.expect("finish l4");
    let (inits, finishes) = count_takeout_rpcs(&cluster.dc1_primary.metrics().await.request_log);
    assert_eq!((inits, finishes), (2, 1));
    let other_id = l_other.id();
    drop(l_other);
    wait_for_takeout_finish(&cluster, other_id.0).await;
    let (inits, finishes) = count_takeout_rpcs(&cluster.dc1_primary.metrics().await.request_log);
    assert_eq!((inits, finishes), (2, 2));

    // 2. New session after finish/drop & concurrent finish/drop vs acquire race (no 0 -> 1 resurrection).
    let mut current = engine
        .acquire_takeout(cfg_default.clone(), &engine.cancel_token())
        .await
        .expect("fresh after finish");
    assert_ne!(current.id(), shared_id);

    for round in 0..40usize {
        let prev_id = current.id();
        let eng = engine.clone();
        let cfg = cfg_default.clone();
        let cancel = engine.cancel_token();

        let (finish_res, next_res) = tokio::join!(
            async {
                if round.is_multiple_of(2) {
                    current.finish(true).await
                } else {
                    drop(current);
                    Ok(())
                }
            },
            eng.acquire_takeout(cfg, &cancel)
        );
        finish_res.expect("finish prev");
        let next = next_res.expect("acquire next");

        if next.id() == prev_id {
            // `next` shares the session, which must stay open: give a wrong finish time to land.
            tokio::time::sleep(Duration::from_millis(20)).await;
        } else {
            // The previous session must close, through a spawned Drop finish on odd rounds.
            wait_for_takeout_finish(&cluster, prev_id.0).await;
        }
        let (inits, finishes) =
            count_takeout_rpcs(&cluster.dc1_primary.metrics().await.request_log);
        assert_eq!(
            inits - finishes,
            1,
            "round {round}: exactly 1 active takeout session must remain open while `next` (id={}, prev={}) is held (inits={inits}, finishes={finishes})",
            next.id().0,
            prev_id.0
        );
        current = next;
    }
    current.finish(true).await.expect("finish final");
    let (inits, finishes) = count_takeout_rpcs(&cluster.dc1_primary.metrics().await.request_log);
    assert_eq!(
        inits, finishes,
        "every initialized takeout must finish cleanly"
    );

    // 3. Cancellation during TAKEOUT_INIT_DELAY, canceled acquire during reuse, & recovery.
    let (pre_delay_inits, pre_delay_finishes) =
        count_takeout_rpcs(&cluster.dc1_primary.metrics().await.request_log);
    assert_eq!(pre_delay_inits, pre_delay_finishes);

    cluster
        .faults
        .update(|f| f.next_takeout_init_delay = Some(30))
        .await;
    let mut delay_rx = engine.subscribe();
    let c1 = CancelToken::new();
    let c1_trig = c1.clone();
    let c1_watcher = tokio::spawn(async move {
        while let Ok(ev) = delay_rx.recv().await {
            if matches!(
                ev,
                EngineEvent::RateLimitWait {
                    kind: tdl_engine::RateLimitKind::TakeoutInitDelay,
                    ..
                }
            ) {
                c1_trig.cancel();
                return true;
            }
        }
        false
    });
    let r1 = engine.acquire_takeout(cfg_default.clone(), &c1).await;
    assert!(r1.expect_err("r1 canceled during delay").is_canceled());
    assert!(
        c1_watcher.await.expect("join c1 watcher"),
        "expected TakeoutInitDelay event before canceling"
    );

    // Pre-canceled caller while an active lease is held must fail without closing the active lease.
    let l_live = engine
        .acquire_takeout(cfg_default.clone(), &engine.cancel_token())
        .await
        .expect("acquire live lease");
    let c_pre = CancelToken::new();
    c_pre.cancel();
    let r_pre = engine.acquire_takeout(cfg_default.clone(), &c_pre).await;
    assert!(r_pre.expect_err("pre-canceled during reuse").is_canceled());
    let (inits, finishes) = count_takeout_rpcs(&cluster.dc1_primary.metrics().await.request_log);
    assert_eq!(
        (inits - pre_delay_inits, finishes - pre_delay_finishes),
        (2, 0),
        "1 rejected TAKEOUT_INIT_DELAY attempt + 1 live session, 0 finishes while l_live is held"
    );
    l_live.finish(true).await.expect("finish l_live");

    // Subsequent fresh acquire succeeds cleanly after cancellations.
    let recovered = engine
        .acquire_takeout(cfg_default, &engine.cancel_token())
        .await
        .expect("acquire after cancel recovery");
    recovered.finish(true).await.expect("finish recovered");

    let (inits, finishes) = count_takeout_rpcs(&cluster.dc1_primary.metrics().await.request_log);
    assert_eq!(
        (inits - pre_delay_inits, finishes - pre_delay_finishes),
        (3, 2)
    );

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
