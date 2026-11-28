use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use sha2::{Digest as _, Sha256};
use tdl_core::{
    AppConfig, ChunkAlign, ChunkBitmap, MediaDescriptor, Namespace, OriginRef, PeerIdKind,
    PeerRefData, TransferId, TransferState, validate_download_chunk,
};
use tdl_engine::{
    CancelToken, DiskIoConfig, EngineConfig, EngineError, EngineEvent, EngineHandle,
    KernelDownloadRequest, KernelUploadRequest, ServeAllowlist, ServeMediaEntry,
    ServeMediaRangeReader, plan_gap_chunks,
};
use tdl_protocol::{BackendConfig, FileLocation, GrammersBackend, MtprotoBackend};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster, MockUserSpec};
use tempfile::tempdir;
use tokio::task::JoinSet;

async fn setup_engine(
    cluster: &MockTelegramCluster,
    mut app: AppConfig,
) -> (tempfile::TempDir, EngineHandle, Arc<GrammersBackend>) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    app.data_dir = data_dir.clone();
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");

    let backend = Arc::new(
        GrammersBackend::connect(
            cluster.build_client_session(),
            BackendConfig {
                max_lanes_per_dc: app.pool_size,
                ..BackendConfig::default()
            },
        )
        .await
        .expect("connect backend"),
    );

    let mut cfg = EngineConfig::from_app_config(app).expect("engine config");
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
                    task_id: None,
                    namespace: Namespace::default(),
                    media: MediaDescriptor {
                        file_name: Some(format!("f_{i}.bin")),
                        mime_type: Some("application/octet-stream".into()),
                        size: Some(1024 * 1024),
                        location: loc,
                        origin: OriginRef::Unknown,
                        message_date: None,
                        grouped_id: None,
                        caption: None,
                    },
                    base_dir: dir,
                    relative_path: PathBuf::from(format!("f_{i}.bin")),
                    create_base_dir: false,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: true,
                    takeout: None,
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
    {
        let lease = engine
            .acquire_takeout(Default::default(), &engine.cancel_token())
            .await
            .expect("acquire takeout after delay");
        assert!(lease.id().0 >= 9000);
        // Drop lease without calling finish() -> spawns finish_takeout(false).
    }

    // Give spawned drop cleanup a brief window to execute.
    tokio::time::sleep(Duration::from_millis(80)).await;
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
    let cancel = CancelToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        c2.cancel();
    });
    let err = engine
        .acquire_takeout(Default::default(), &cancel)
        .await
        .expect_err("cancel during takeout delay");
    assert!(err.is_canceled());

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
    tokio::time::sleep(Duration::from_millis(80)).await;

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
async fn single_flight_file_reference_refresh_for_message_user_and_chat_photos() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x55);
    let stale_ref = vec![1, 2, 3, 4];
    let fresh_ref = vec![9, 8, 7, 6];

    cluster.seed_file(3100, payload.clone()).await;
    cluster.set_fresh_file_ref(fresh_ref.clone()).await;
    let peer = PeerRefData {
        id: 777,
        kind: PeerIdKind::Channel,
        access_hash: Some(888),
    };
    cluster
        .seed_message(MockMessageSpec {
            id: 12,
            peer_id: 777,
            grouped_id: None,
            text: "msg".into(),
            file_id: 3100,
            file_name: "big.bin".into(),
            dc_id: 1,
            file_ref: stale_ref.clone(),
        })
        .await;
    cluster
        .faults
        .update(|f| {
            f.expired_file_refs.insert(stale_ref.clone());
        })
        .await;

    let app = AppConfig {
        threads: 4,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;
    let out_dir = tmp.path().join("dl");

    let res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("big.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(payload.len() as u64),
                    location: FileLocation::Document {
                        dc_id: 1,
                        id: 3100,
                        access_hash: 3100 * 111,
                        file_reference: stale_ref,
                        thumb_size: None,
                    },
                    origin: OriginRef::Message {
                        peer,
                        message_id: 12,
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("big.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("download after single-flight refresh");

    let got = std::fs::read(&res.destination).expect("read");
    assert_eq!(Sha256::digest(&got), Sha256::digest(&payload));

    // Verify channels.getMessages (0xad8c9a23) was invoked ONLY ONCE despite 4 parallel workers!
    let dc1_log = cluster.dc1_primary.metrics().await.request_log;
    let refresh_calls = dc1_log
        .iter()
        .filter(|r| r.constructor_id == 0xad8c_9a23)
        .count();
    assert_eq!(
        refresh_calls, 1,
        "4 concurrent workers must deduplicate FILE_REFERENCE_EXPIRED into 1 refresh call"
    );

    // Also test UserProfile and ChatPhoto refresh inside TransferKernel!
    let user_photo = MockTelegramCluster::deterministic_bytes(16_384, 0x66);
    cluster.seed_peer_photo(5001, user_photo.clone()).await;
    cluster
        .seed_user(MockUserSpec {
            id: 501,
            access_hash: 111,
            username: None,
            first_name: Some("Bob".into()),
            last_name: None,
            phone: None,
            photo_id: Some((5001, 1)),
        })
        .await;
    cluster
        .faults
        .update(|f| {
            f.expired_peer_photos.insert(4999);
        })
        .await;

    let up_res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("bob.jpg".into()),
                    mime_type: Some("image/jpeg".into()),
                    size: Some(user_photo.len() as u64),
                    location: FileLocation::PeerPhoto {
                        dc_id: 1,
                        peer: PeerRefData {
                            id: 501,
                            kind: PeerIdKind::User,
                            access_hash: Some(111),
                        },
                        photo_id: 4999,
                        big: true,
                    },
                    origin: OriginRef::UserProfile {
                        user: PeerRefData {
                            id: 501,
                            kind: PeerIdKind::User,
                            access_hash: Some(111),
                        },
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("bob.jpg"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("UserProfile refresh download");
    assert_eq!(std::fs::read(up_res.destination).expect("read"), user_photo);

    let chat_photo = MockTelegramCluster::deterministic_bytes(12_288, 0x77);
    cluster.seed_peer_photo(6002, chat_photo.clone()).await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 602,
            access_hash: 222,
            title: "Chan".into(),
            username: None,
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: Some((6002, 1)),
        })
        .await;
    cluster
        .faults
        .update(|f| {
            f.expired_peer_photos.insert(5999);
        })
        .await;
    let ch_res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("chan.jpg".into()),
                    mime_type: Some("image/jpeg".into()),
                    size: Some(chat_photo.len() as u64),
                    location: FileLocation::PeerPhoto {
                        dc_id: 1,
                        peer: PeerRefData {
                            id: 602,
                            kind: PeerIdKind::Channel,
                            access_hash: Some(222),
                        },
                        photo_id: 5999,
                        big: true,
                    },
                    origin: OriginRef::ChatPhoto {
                        chat: PeerRefData {
                            id: 602,
                            kind: PeerIdKind::Channel,
                            access_hash: Some(222),
                        },
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("chan.jpg"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("ChatPhoto refresh download");
    assert_eq!(std::fs::read(ch_res.destination).expect("read"), chat_photo);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn fault_injection_flood_migrate_cdn_partial_tamper_and_tcp_drop() {
    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let out_dir = tmp.path().join("faults");
    let mut rx = engine.subscribe();

    // 1. FLOOD_WAIT_X -> WaitingRateLimit -> RateLimitWait -> resumes cleanly + FILE_MIGRATE_X -> DC2
    let p1 = MockTelegramCluster::deterministic_bytes(524_288, 0x81);
    let loc1 = cluster.seed_file(4100, p1.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.next_flood_wait = Some((1, true));
            f.migrate_file_to_dc.insert(4100, 2);
            f.drop_tcp_after_get_file_requests = Some(1);
        })
        .await;

    let res1 = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("migrate_flood.bin".into()),
                    mime_type: None,
                    size: Some(p1.len() as u64),
                    location: loc1,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("migrate_flood.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("download after flood+migrate+tcp_drop");
    assert_eq!(
        Sha256::digest(std::fs::read(&res1.destination).expect("read")),
        Sha256::digest(&p1)
    );

    let mut saw_waiting_rl = false;
    let mut saw_rate_limit_ev = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            EngineEvent::TaskStateChanged {
                to: TransferState::WaitingRateLimit,
                ..
            }
        ) {
            saw_waiting_rl = true;
        }
        if matches!(ev, EngineEvent::RateLimitWait { premium: true, .. }) {
            saw_rate_limit_ev = true;
        }
    }
    assert!(saw_waiting_rl && saw_rate_limit_ev);

    // 2. CdnRedirect + reuploadCdnFile + HashCoverage::Partial offset-advance loop
    let p2 = MockTelegramCluster::deterministic_bytes(524_288, 0x82);
    let loc2 = cluster.seed_file(4200, p2.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(4200);
            f.require_reupload_once = true;
            f.partial_cdn_hashes_max_blocks = Some(1); // 1 block = 128 KiB per query -> Partial coverage!
        })
        .await;

    let res2 = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("cdn_partial.bin".into()),
                    mime_type: None,
                    size: Some(p2.len() as u64),
                    location: loc2,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("cdn_partial.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("CDN download with HashCoverage::Partial");
    assert_eq!(
        Sha256::digest(std::fs::read(&res2.destination).expect("read")),
        Sha256::digest(&p2)
    );

    // 3. Corrupted CDN FileHash -> falls back to master DC and completes
    let p3 = MockTelegramCluster::deterministic_bytes(262_144, 0x83);
    let loc3 = cluster.seed_file(4300, p3.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.partial_cdn_hashes_max_blocks = None;
            f.cdn_redirect_files.insert(4300);
            f.tamper_cdn_offsets.insert(0);
        })
        .await;

    let res3 = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("cdn_fallback.bin".into()),
                    mime_type: None,
                    size: Some(p3.len() as u64),
                    location: loc3,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("cdn_fallback.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("CDN tamper fallback to master DC");
    assert_eq!(
        Sha256::digest(std::fs::read(&res3.destination).expect("read")),
        Sha256::digest(&p3)
    );

    // 4. Unknown-size download (`media.size == None`)
    let p4 = MockTelegramCluster::deterministic_bytes(300_000, 0x84);
    let loc4 = cluster.seed_file(4400, p4.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.clear();
            f.tamper_cdn_offsets.clear();
        })
        .await;
    let res4 = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("unknown_size.bin".into()),
                    mime_type: None,
                    size: None,
                    location: loc4,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("unknown_size.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("unknown-size download");
    assert_eq!(res4.total_bytes, p4.len() as u64);
    assert_eq!(
        Sha256::digest(std::fs::read(&res4.destination).expect("read")),
        Sha256::digest(&p4)
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn crash_resume_part_header_crc32_mismatch_and_mtime() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x91);
    let loc = cluster.seed_file(5100, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;

    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    let task_id = TransferId::new();
    let media = MediaDescriptor {
        file_name: Some("resume.bin".into()),
        mime_type: Some("application/octet-stream".into()),
        size: Some(payload.len() as u64),
        location: loc.clone(),
        origin: OriginRef::Unknown,
        message_date: None,
        grouped_id: None,
        caption: None,
    };

    // Phase 1: Start download with threads=1 and cancel mid-transfer after >=1 chunk finishes.
    {
        let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
            .await
            .expect("open storage");
        let secrets =
            SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
        let backend = Arc::new(
            GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
                .await
                .expect("connect"),
        );
        let cfg = EngineConfig::from_app_config(AppConfig {
            data_dir: data_dir.clone(),
            threads: 1,
            ..AppConfig::default()
        })
        .expect("cfg");
        let engine = EngineHandle::open(
            cfg,
            storage,
            secrets,
            Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
            Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
        )
        .await
        .expect("open");

        let mut rx = engine.subscribe();
        let cancel = engine.cancel_token();
        let c_wait = cancel.clone();
        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let EngineEvent::TransferProgress(snap) = ev
                    && snap.bytes_done >= 524_288
                {
                    c_wait.cancel();
                    break;
                }
            }
        });

        let err = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: Some(task_id),
                    namespace: Namespace::default(),
                    media: media.clone(),
                    base_dir: out_dir.clone(),
                    relative_path: PathBuf::from("resume.bin"),
                    create_base_dir: false,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: true,
                    takeout: None,
                },
                cancel,
            )
            .await
            .expect_err("canceled mid-transfer");
        assert!(err.is_canceled());
        engine.shutdown().await.expect("shutdown");
        backend.shutdown().await;
    }

    // Phase 2: Reopen storage & reconcile -> verify preserved_for_resume and finish download!
    cluster.faults.update(|f| f.chunk_delay = None).await;
    {
        let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
            .await
            .expect("reopen storage");
        let secrets =
            SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
        let backend = Arc::new(
            GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
                .await
                .expect("connect"),
        );
        let cfg = EngineConfig::from_app_config(AppConfig {
            data_dir: data_dir.clone(),
            ..AppConfig::default()
        })
        .expect("cfg");
        let engine = EngineHandle::open(
            cfg,
            storage,
            secrets,
            Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
            Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
        )
        .await
        .expect("reopen");

        let report = engine.reconcile_on_startup().await.expect("reconcile");
        assert!(
            report.preserved_for_resume.contains(&task_id),
            "expected preserved_for_resume, got {report:?}"
        );

        let res = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: Some(task_id),
                    namespace: Namespace::default(),
                    media: media.clone(),
                    base_dir: out_dir.clone(),
                    relative_path: PathBuf::from("resume.bin"),
                    create_base_dir: false,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: true,
                    takeout: None,
                },
                engine.cancel_token(),
            )
            .await
            .expect("resumed download completes");
        assert!(res.resumed_bytes >= 524_288);
        assert_eq!(res.mtime, Some(1_700_000_000));
        let meta = std::fs::metadata(&res.destination).expect("meta");
        let mtime_secs = meta
            .modified()
            .expect("mtime")
            .duration_since(UNIX_EPOCH)
            .expect("epoch")
            .as_secs();
        assert_eq!(mtime_secs, 1_700_000_000);
        assert_eq!(
            Sha256::digest(std::fs::read(&res.destination).expect("read")),
            Sha256::digest(&payload)
        );
        engine.shutdown().await.expect("shutdown");
        backend.shutdown().await;
    }

    // Phase 3: Corrupted .part header triggers part_header_crc32 mismatch bitmap reset!
    {
        let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
            .await
            .expect("reopen storage");
        let bad_id = TransferId::new();
        let part_p = out_dir.join("corrupt.bin.part");
        let mut fake_part = vec![0xAAu8; 8192];
        let good_crc = tdl_storage::compute_part_header_crc32(&fake_part);
        // Corrupt header bytes on disk after recording good_crc!
        fake_part[10] ^= 0xff;
        std::fs::write(&part_p, &fake_part).expect("write corrupt part");

        let mut task = tdl_core::TransferTask::new(
            Namespace::default(),
            tdl_core::TransferKind::Download,
            1_048_576,
            100,
        );
        task.id = bad_id;
        task.staging_path = Some(part_p);
        task.destination = Some(out_dir.join("corrupt.bin"));
        storage
            .upsert_task_with_crc(&task, Some(good_crc))
            .await
            .expect("upsert");
        storage
            .mark_chunk_done(bad_id, 1_048_576, 0, 8192, Some(good_crc), 200)
            .await
            .expect("mark done");

        let report = storage.reconcile_on_startup(300).await.expect("reconcile");
        assert!(
            report.bitmaps_reset.contains(&bad_id),
            "corrupted .part header must reset bitmap, got {report:?}"
        );
        storage.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn disk_error_not_swallowed_and_upload_small_and_big() {
    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    // 1. Existing destination with overwrite=false must fail explicitly (zero swallowed error)
    let out_dir = tmp.path().join("err_dir");
    std::fs::create_dir_all(&out_dir).expect("mkdir");
    let existing = out_dir.join("exists.bin");
    std::fs::write(&existing, b"keep").expect("write");
    let loc = cluster.seed_file(6100, vec![1u8; 4096]).await;
    let err = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("exists.bin".into()),
                    mime_type: None,
                    size: Some(4096),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("exists.bin"),
                create_base_dir: false,
                overwrite: false,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("must reject clobber when overwrite=false");
    assert!(matches!(err, EngineError::InvalidInput(_)));

    // 2. Small upload (<= 10 MiB) + Big upload (> 10 MiB)
    let small_src = tmp.path().join("small_up.bin");
    let small_bytes = MockTelegramCluster::deterministic_bytes(1_500_000, 0x31);
    std::fs::write(&small_src, &small_bytes).expect("write small");
    let up_small = engine
        .run_upload(
            KernelUploadRequest {
                task_id: None,
                namespace: Namespace::default(),
                source_path: small_src,
                upload_name: "small_up.bin".into(),
                mime_type: "application/octet-stream".into(),
                is_photo: false,
                caption: "small".into(),
                restart: false,
            },
            engine.cancel_token(),
        )
        .await
        .expect("small upload");
    assert!(!up_small.descriptor.is_big);
    assert!(!up_small.descriptor.md5_checksum.is_empty());
    let (got_small, is_big_srv) = cluster
        .get_uploaded_file(up_small.descriptor.file_id)
        .await
        .expect("uploaded");
    assert!(!is_big_srv);
    assert_eq!(got_small, small_bytes);

    let big_src = tmp.path().join("big_up.bin");
    let big_bytes = MockTelegramCluster::deterministic_bytes(11 * 1024 * 1024, 0x32);
    std::fs::write(&big_src, &big_bytes).expect("write big");
    let up_big = engine
        .run_upload(
            KernelUploadRequest {
                task_id: None,
                namespace: Namespace::default(),
                source_path: big_src,
                upload_name: "big_up.bin".into(),
                mime_type: "application/octet-stream".into(),
                is_photo: false,
                caption: "big".into(),
                restart: false,
            },
            engine.cancel_token(),
        )
        .await
        .expect("big upload");
    assert!(up_big.descriptor.is_big);
    let (got_big, is_big_srv2) = cluster
        .get_uploaded_file(up_big.descriptor.file_id)
        .await
        .expect("uploaded big");
    assert!(is_big_srv2);
    assert_eq!(Sha256::digest(&got_big), Sha256::digest(&big_bytes));

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn bounded_disk_writer_memory_bound_under_slow_disk_and_serve_allowlist() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(1_500_000, 0x45);
    let loc = cluster.seed_file(7100, payload.clone()).await;

    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let cfg = EngineConfig {
        app: AppConfig {
            data_dir: data_dir.clone(),
            ..AppConfig::default()
        },
        disk: DiskIoConfig {
            write_queue_chunks: 2,
            max_buffered_bytes: 524_288,
            ..DiskIoConfig::default()
        },
        ..EngineConfig::default()
    };
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let backend = Arc::new(
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect"),
    );
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("engine");

    // ServeAllowlist + ServeMediaRangeReader unaligned multi-chunk range reads
    let entry = ServeMediaEntry {
        dialog_id: 99,
        message_id: 7,
        file_name: "stream.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: payload.len() as u64,
        mtime: Some(1_700_000_000),
        media: MediaDescriptor {
            file_name: Some("stream.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(payload.len() as u64),
            location: loc,
            origin: OriginRef::Unknown,
            message_date: None,
            grouped_id: None,
            caption: None,
        },
    };
    let allowlist = ServeAllowlist::new([entry.clone()]);
    assert!(allowlist.get(99, 7).await.is_some());
    assert!(allowlist.get(99, 8).await.is_none());

    let reader: ServeMediaRangeReader = engine.open_serve_reader(entry);
    // Read spanning across 512 KiB boundary with unaligned start/len
    let slice = reader
        .read_range(500_000, 100_000, &engine.cancel_token())
        .await
        .expect("read_range");
    assert_eq!(slice.as_ref(), &payload[500_000..600_000]);

    // Read tail past EOF clamps cleanly
    let tail = reader
        .read_range(1_490_000, 50_000, &engine.cancel_token())
        .await
        .expect("read tail");
    assert_eq!(tail.as_ref(), &payload[1_490_000..]);

    // Task lifecycle control: pause_task -> resume_task -> cancel_task
    let mut task = tdl_core::TransferTask::new(
        Namespace::default(),
        tdl_core::TransferKind::Download,
        4096,
        100,
    );
    let ctrl_id = task.id;
    task.staging_path = Some(tmp.path().join("ctrl.bin.part"));
    task.destination = Some(tmp.path().join("ctrl.bin"));
    engine.storage().upsert_task(&task).await.expect("upsert");
    engine.pause_task(ctrl_id).await.expect("pause");
    assert_eq!(
        engine
            .get_task(ctrl_id)
            .await
            .expect("get")
            .expect("some")
            .state,
        TransferState::Paused
    );
    engine.resume_task(ctrl_id).await.expect("resume");
    assert_eq!(
        engine
            .get_task(ctrl_id)
            .await
            .expect("get")
            .expect("some")
            .state,
        TransferState::Queued
    );
    engine.cancel_task(ctrl_id).await.expect("cancel");
    assert_eq!(
        engine
            .get_task(ctrl_id)
            .await
            .expect("get")
            .expect("some")
            .state,
        TransferState::Canceled
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn prop_plan_gap_chunks_always_satisfies_protocol_invariants(
        total_size in 1u64..(4 * 1024 * 1024),
        gap_start in 0u64..(2 * 1024 * 1024),
        gap_len in 1u64..(2 * 1024 * 1024),
        part_shift in 12u32..=19u32,
        precise in any::<bool>(),
    ) {
        let start = gap_start.min(total_size - 1);
        let end = (start + gap_len).min(total_size);
        let part_size = 1i32 << part_shift;
        let align = if precise { ChunkAlign::Precise1KiB } else { ChunkAlign::Standard4KiB };
        let specs = plan_gap_chunks(start, end, part_size, align).expect("plan");
        let mut bm = ChunkBitmap::new(end);
        if start > 0 {
            bm.mark_range_done(0, start).expect("mark prefix");
        }
        for spec in &specs {
            prop_assert!(validate_download_chunk(spec.offset, spec.limit, spec.precise).is_ok());
            bm.mark_range_done(spec.offset, spec.limit as u64).expect("mark spec");
        }
        prop_assert!(bm.is_complete());
    }
}

#[test]
fn prop_serve_range_reader_matches_ground_truth_for_arbitrary_ranges() {
    let rt = tokio::runtime::Runtime::new().expect("rt");
    rt.block_on(async {
        let cluster = MockTelegramCluster::start().await;
        let file_size = 1_200_000usize;
        let payload = MockTelegramCluster::deterministic_bytes(file_size, 0xAB);
        let loc = cluster.seed_file(8100, payload.clone()).await;
        let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

        let entry = ServeMediaEntry {
            dialog_id: 1,
            message_id: 1,
            file_name: "prop.bin".into(),
            mime_type: "application/octet-stream".into(),
            total_size: file_size as u64,
            mtime: None,
            media: MediaDescriptor {
                file_name: Some("prop.bin".into()),
                mime_type: Some("application/octet-stream".into()),
                size: Some(file_size as u64),
                location: loc,
                origin: OriginRef::Unknown,
                message_date: None,
                grouped_id: None,
                caption: None,
            },
        };
        let reader = engine.open_serve_reader(entry);

        let mut runner = proptest::test_runner::TestRunner::default();
        let strat = (0u64..(file_size as u64 + 1000), 0usize..700_000);
        for _ in 0..24 {
            let (off, len) = strat.new_tree(&mut runner).expect("tree").current();
            let got = reader
                .read_range(off, len, &engine.cancel_token())
                .await
                .expect("read_range");
            let start = (off as usize).min(file_size);
            let end = start.saturating_add(len).min(file_size);
            assert_eq!(got.as_ref(), &payload[start..end]);
        }

        engine.shutdown().await.expect("shutdown");
        backend.shutdown().await;
    });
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
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("takeout.bin".into()),
                    mime_type: None,
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("takeout.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: Some(Arc::clone(&lease)),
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

#[tokio::test]
async fn unknown_size_cdn_download_with_partial_hashes_and_unaligned_length() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(1_200_123, 0x33);
    let loc = cluster.seed_file(9200, payload.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(9200);
            f.partial_cdn_hashes_max_blocks = Some(1);
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mut rx = engine.subscribe();
    let out_dir = tmp.path().join("unknown_cdn");

    let res = tokio::time::timeout(
        Duration::from_secs(30),
        engine.run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("stream_cdn.bin".into()),
                    mime_type: None,
                    size: None,
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("stream_cdn.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        ),
    )
    .await
    .expect("unknown-size CDN download must not hang")
    .expect("unknown-size CDN download ok");

    assert_eq!(res.total_bytes, 1_200_123);
    let disk = std::fs::read(&res.destination).expect("read");
    assert_eq!(Sha256::digest(&disk), Sha256::digest(&payload));

    let mut saw_progress = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, EngineEvent::TransferProgress(_)) {
            saw_progress = true;
        }
    }
    assert!(
        saw_progress,
        "unknown-size download must emit TransferProgress"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn file_reference_expired_total_size_shrink_and_grow() {
    let cluster = MockTelegramCluster::start().await;
    let peer = PeerRefData {
        id: 930,
        kind: PeerIdKind::Channel,
        access_hash: Some(9300),
    };

    // 1. Shrink: 1_048_576 -> 524_288
    let shrink_payload = MockTelegramCluster::deterministic_bytes(524_288, 0x41);
    let stale_shrink = vec![1, 1, 1, 1];
    let fresh_ref = vec![9, 9, 9, 9];
    cluster.seed_file(9301, shrink_payload.clone()).await;
    cluster.set_fresh_file_ref(fresh_ref.clone()).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 1,
            peer_id: 930,
            grouped_id: None,
            text: "shrink".into(),
            file_id: 9301,
            file_name: "shrink.bin".into(),
            dc_id: 1,
            file_ref: stale_shrink.clone(),
        })
        .await;
    cluster
        .faults
        .update(|f| {
            f.expired_file_refs.insert(stale_shrink.clone());
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let out_dir = tmp.path().join("size_change");

    let res_shrink = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("shrink.bin".into()),
                    mime_type: None,
                    size: Some(1_048_576),
                    location: FileLocation::Document {
                        dc_id: 1,
                        id: 9301,
                        access_hash: 9301 * 111,
                        file_reference: stale_shrink,
                        thumb_size: None,
                    },
                    origin: OriginRef::Message {
                        peer: peer.clone(),
                        message_id: 1,
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("shrink.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("shrink download");
    assert_eq!(res_shrink.total_bytes, 524_288);
    let shrink_disk = std::fs::read(&res_shrink.destination).expect("read shrink");
    assert_eq!(shrink_disk.len(), 524_288);
    assert_eq!(
        Sha256::digest(&shrink_disk),
        Sha256::digest(&shrink_payload)
    );

    // 2. Grow: 1000 -> 1_048_576 with mid-transfer cancel & resume (verifying crc_4096!)
    let grow_payload = MockTelegramCluster::deterministic_bytes(1_048_576, 0x42);
    let stale_grow = vec![2, 2, 2, 2];
    cluster.seed_file(9302, grow_payload.clone()).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 2,
            peer_id: 930,
            grouped_id: None,
            text: "grow".into(),
            file_id: 9302,
            file_name: "grow.bin".into(),
            dc_id: 1,
            file_ref: stale_grow.clone(),
        })
        .await;
    cluster
        .faults
        .update(|f| {
            f.expired_file_refs.insert(stale_grow.clone());
            f.chunk_delay = Some(Duration::from_millis(60));
        })
        .await;

    let grow_id = TransferId::new();
    let mut rx = engine.subscribe();
    let cancel = engine.cancel_token();
    let c_wait = cancel.clone();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if let EngineEvent::TransferProgress(snap) = ev
                && snap.task_id == grow_id
                && snap.bytes_done >= 524_288
            {
                c_wait.cancel();
                break;
            }
        }
    });

    let err = engine
        .run_download(
            KernelDownloadRequest {
                task_id: Some(grow_id),
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("grow.bin".into()),
                    mime_type: None,
                    size: Some(1000),
                    location: FileLocation::Document {
                        dc_id: 1,
                        id: 9302,
                        access_hash: 9302 * 111,
                        file_reference: stale_grow,
                        thumb_size: None,
                    },
                    origin: OriginRef::Message {
                        peer: peer.clone(),
                        message_id: 2,
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("grow.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            cancel,
        )
        .await
        .expect_err("canceled mid-grow");
    assert!(err.is_canceled());

    let (bm, crc_opt) = engine
        .storage()
        .get_bitmap_with_crc(grow_id)
        .await
        .expect("get_bitmap")
        .expect("some bitmap");
    assert_eq!(bm.total_size(), 1_048_576);
    assert_eq!(
        crc_opt,
        Some(tdl_storage::compute_part_header_crc32(
            &grow_payload[..4096]
        )),
        "part_header_crc32 must reflect 4096-byte header after size grow from 1000"
    );

    // Resume grow task cleanly with fresh location and verify full file.
    cluster.faults.update(|f| f.chunk_delay = None).await;
    let report = engine.reconcile_on_startup().await.expect("reconcile");
    assert!(
        report.preserved_for_resume.contains(&grow_id),
        "grow task must survive reconcile_on_startup without CRC mismatch: {report:?}"
    );
    let res_grow = engine
        .run_download(
            KernelDownloadRequest {
                task_id: Some(grow_id),
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("grow.bin".into()),
                    mime_type: None,
                    size: Some(1_048_576),
                    location: FileLocation::Document {
                        dc_id: 1,
                        id: 9302,
                        access_hash: 9302 * 111,
                        file_reference: fresh_ref,
                        thumb_size: None,
                    },
                    origin: OriginRef::Message {
                        peer,
                        message_id: 2,
                    },
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("grow.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("resume grow download");
    assert_eq!(res_grow.total_bytes, 1_048_576);
    assert_eq!(
        Sha256::digest(std::fs::read(&res_grow.destination).expect("read grow")),
        Sha256::digest(&grow_payload)
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn non_4kib_aligned_hash_coverage_partial_falls_back_cleanly() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(20_000, 0x51);
    let loc = cluster.seed_file(9400, payload.clone()).await;

    let h0: [u8; 32] = Sha256::digest(&payload[0..4096]).into();
    let h1: [u8; 32] = Sha256::digest(&payload[4096..10_000]).into();
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(9400);
            f.custom_cdn_hashes = Some(vec![
                tdl_protocol::FileHashEntry {
                    offset: 0,
                    limit: 4096,
                    hash: h0,
                },
                tdl_protocol::FileHashEntry {
                    offset: 4096,
                    limit: 5904,
                    hash: h1,
                },
            ]);
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let out_dir = tmp.path().join("unaligned_partial");

    let res = tokio::time::timeout(
        Duration::from_secs(30),
        engine.run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("unaligned.bin".into()),
                    mime_type: None,
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("unaligned.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        ),
    )
    .await
    .expect("must not spin in infinite loop")
    .expect("download completes via master DC fallback");

    assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
    let cdn_reqs = cluster.dc203_cdn.metrics().await.request_log.len();
    assert!(
        cdn_reqs <= 4,
        "CDN must not spin on non-4KiB HashCoverage::Partial (saw {cdn_reqs} requests)"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn serve_reader_rejects_untrusted_cdn_empty_eof_and_truncated_master_stream() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(262_144, 0x61);
    let loc = cluster.seed_file(9500, payload.clone()).await;

    // 1. Untrusted CDN returns [0..131_072) hashes, empty hashes from 131_072, and empty CdnFile at 131_072.
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(9500);
            f.partial_cdn_hashes_max_blocks = Some(1);
            f.omit_cdn_hashes_from_offset = Some(131_072);
            f.truncate_cdn_offsets.insert(131_072, 0);
        })
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let entry = ServeMediaEntry {
        dialog_id: 50,
        message_id: 1,
        file_name: "cdn_lie.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: payload.len() as u64,
        mtime: None,
        media: MediaDescriptor {
            file_name: Some("cdn_lie.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(payload.len() as u64),
            location: loc,
            origin: OriginRef::Unknown,
            message_date: None,
            grouped_id: None,
            caption: None,
        },
    };
    let reader = engine.open_serve_reader(entry);
    let full = reader
        .read_range(0, 262_144, &engine.cancel_token())
        .await
        .expect("must fall back to master DC and return full 262_144 bytes");
    assert_eq!(full.len(), 262_144);
    assert_eq!(full.as_ref(), payload.as_slice());

    // 2. Direct ServeMediaRangeReader integrity check: if master DC prematurely returns EOF before entry.total_size, fail with EngineError::Integrity.
    let short_loc = cluster.seed_file(9501, payload[..131_072].to_vec()).await;
    let bad_entry = ServeMediaEntry {
        dialog_id: 50,
        message_id: 2,
        file_name: "short_master.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: 262_144,
        mtime: None,
        media: MediaDescriptor {
            file_name: Some("short_master.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(262_144),
            location: short_loc,
            origin: OriginRef::Unknown,
            message_date: None,
            grouped_id: None,
            caption: None,
        },
    };
    let bad_reader = engine.open_serve_reader(bad_entry);
    let err = bad_reader
        .read_range(0, 262_144, &engine.cancel_token())
        .await
        .expect_err("must reject premature EOF instead of truncating");
    assert!(matches!(err, EngineError::Integrity(_)), "got {err:?}");

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn cancel_task_on_active_upload_transitions_to_canceled() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .faults
        .update(|f| f.upload_delay = Some(Duration::from_millis(80)))
        .await;
    let app = AppConfig {
        threads: 1,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;
    let src = tmp.path().join("cancel_up.bin");
    let data = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x71);
    std::fs::write(&src, &data).expect("write");

    let up_id = TransferId::new();
    let eng = engine.clone();
    let handle = tokio::spawn(async move {
        eng.run_upload(
            KernelUploadRequest {
                task_id: Some(up_id),
                namespace: Namespace::default(),
                source_path: src,
                upload_name: "cancel_up.bin".into(),
                mime_type: "application/octet-stream".into(),
                is_photo: false,
                caption: String::new(),
                restart: false,
            },
            eng.cancel_token(),
        )
        .await
    });

    // Wait until upload task is active in Running state, then call engine.cancel_task(up_id).
    for _ in 0..50 {
        if let Ok(Some(t)) = engine.get_task(up_id).await
            && t.state == TransferState::Running
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    engine.cancel_task(up_id).await.expect("cancel_task");
    let res = handle.await.expect("join");
    assert!(matches!(res, Err(EngineError::Canceled)));
    let task = engine
        .get_task(up_id)
        .await
        .expect("get_task")
        .expect("task exists");
    assert_eq!(task.state, TransferState::Canceled);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn bounded_disk_writer_backpressure_and_upload_fault_resume() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(4 * 1024 * 1024, 0x88);
    let loc = cluster.seed_file(9600, payload.clone()).await;

    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let backend = Arc::new(
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect"),
    );

    let cfg = EngineConfig {
        app: AppConfig {
            data_dir: data_dir.clone(),
            threads: 8,
            ..AppConfig::default()
        },
        disk: DiskIoConfig {
            write_queue_chunks: 2,
            max_buffered_bytes: 524_288,
            ..DiskIoConfig::default()
        },
        max_chunk_retries: 0,
        ..EngineConfig::default()
    };
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("engine");

    // 1. Real BoundedDiskWriter slow-disk / bounded-queue backpressure download (8 workers, queue=2, cap=512 KiB)
    let out_dir = tmp.path().join("bounded_dl");
    let dl_res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("bounded_4m.bin".into()),
                    mime_type: None,
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("bounded_4m.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("bounded backpressure download");
    assert_eq!(
        Sha256::digest(std::fs::read(&dl_res.destination).expect("read")),
        Sha256::digest(&payload)
    );

    // Also test BoundedDiskWriter direct concurrent writes with tight queue/byte bounds
    let direct_paths = tdl_engine::resolve_download_paths(
        tmp.path(),
        PathBuf::from("direct_bounded.bin").as_path(),
        TransferId::new(),
        false,
    )
    .expect("paths");
    let direct_writer = Arc::new(
        tdl_engine::BoundedDiskWriter::open(
            direct_paths,
            2 * 1024 * 1024,
            false,
            &DiskIoConfig {
                write_queue_chunks: 1,
                max_buffered_bytes: 524_288,
                ..DiskIoConfig::default()
            },
        )
        .await
        .expect("open writer"),
    );
    let direct_data = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x89);
    let mut wset = JoinSet::new();
    for idx in 0..4usize {
        let w = Arc::clone(&direct_writer);
        let chunk = direct_data[idx * 524_288..(idx + 1) * 524_288].to_vec();
        wset.spawn(async move { w.write_chunk((idx * 524_288) as u64, chunk.into()).await });
    }
    while let Some(r) = wset.join_next().await {
        r.expect("join").expect("write ok");
    }
    let finalized = Arc::try_unwrap(direct_writer)
        .expect("sole ref")
        .finalize(true, None, true)
        .await
        .expect("finalize");
    assert_eq!(std::fs::read(finalized).expect("read"), direct_data);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;

    // 2. Upload fault-injection resume: drop TCP after 2 saveFilePart requests, then resume same task_id!
    let up_src = tmp.path().join("resume_up.bin");
    let up_bytes = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x92);
    std::fs::write(&up_src, &up_bytes).expect("write");
    let up_id = TransferId::new();

    // Phase 1: drop TCP after 2 saveFilePart requests (with max_chunk_retries=0 so it persists Failed + partial bitmap)
    cluster
        .faults
        .update(|f| f.drop_tcp_after_save_part_requests = Some(2))
        .await;
    {
        let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
            .await
            .expect("open");
        let secrets =
            SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
        let backend1 = Arc::new(
            GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
                .await
                .expect("connect"),
        );
        let cfg1 = EngineConfig {
            app: AppConfig {
                data_dir: data_dir.clone(),
                threads: 1,
                ..AppConfig::default()
            },
            max_chunk_retries: 0,
            ..EngineConfig::default()
        };
        let eng1 = EngineHandle::open(
            cfg1,
            storage,
            secrets,
            Arc::clone(&backend1) as Arc<dyn MtprotoBackend>,
            Arc::clone(&backend1) as Arc<dyn tdl_protocol::MediaPool>,
        )
        .await
        .expect("open");
        let err = eng1
            .run_upload(
                KernelUploadRequest {
                    task_id: Some(up_id),
                    namespace: Namespace::default(),
                    source_path: up_src.clone(),
                    upload_name: "resume_up.bin".into(),
                    mime_type: "application/octet-stream".into(),
                    is_photo: false,
                    caption: String::new(),
                    restart: false,
                },
                eng1.cancel_token(),
            )
            .await
            .expect_err("Phase 1 must fail on TCP drop with max_chunk_retries=0");
        assert!(matches!(err, EngineError::Protocol(_)));
        let t = eng1
            .get_task(up_id)
            .await
            .expect("get_task")
            .expect("exists");
        assert_eq!(t.state, TransferState::Failed);
        assert_eq!(t.bitmap.completed_bytes(), 2 * 524_288);
        eng1.shutdown().await.expect("shutdown");
        backend1.shutdown().await;
    }

    // Phase 2: clear TCP drop and resume same task_id -> uploads only the remaining 2 parts!
    let before_save_count = cluster
        .dc1_media
        .metrics()
        .await
        .request_log
        .iter()
        .filter(|r| r.constructor_id == 0xb304_a621)
        .count();
    {
        let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
            .await
            .expect("open");
        let secrets =
            SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
        let backend2 = Arc::new(
            GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
                .await
                .expect("connect"),
        );
        let cfg2 = EngineConfig::from_app_config(AppConfig {
            data_dir: data_dir.clone(),
            ..AppConfig::default()
        })
        .expect("cfg2");
        let eng2 = EngineHandle::open(
            cfg2,
            storage,
            secrets,
            Arc::clone(&backend2) as Arc<dyn MtprotoBackend>,
            Arc::clone(&backend2) as Arc<dyn tdl_protocol::MediaPool>,
        )
        .await
        .expect("open");
        let up_res = eng2
            .run_upload(
                KernelUploadRequest {
                    task_id: Some(up_id),
                    namespace: Namespace::default(),
                    source_path: up_src,
                    upload_name: "resume_up.bin".into(),
                    mime_type: "application/octet-stream".into(),
                    is_photo: false,
                    caption: String::new(),
                    restart: false,
                },
                eng2.cancel_token(),
            )
            .await
            .expect("resumed upload succeeds");
        let (srv_bytes, _) = cluster
            .get_uploaded_file(up_res.descriptor.file_id)
            .await
            .expect("uploaded file present");
        assert_eq!(Sha256::digest(&srv_bytes), Sha256::digest(&up_bytes));
        let after_save_count = cluster
            .dc1_media
            .metrics()
            .await
            .request_log
            .iter()
            .filter(|r| r.constructor_id == 0xb304_a621)
            .count();
        assert_eq!(
            after_save_count - before_save_count,
            2,
            "Phase 2 must only upload the 2 remaining parts"
        );
        eng2.shutdown().await.expect("shutdown");
        backend2.shutdown().await;
    }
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
    drop(l_other);
    tokio::time::sleep(Duration::from_millis(50)).await;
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

        // Allow any spawned Drop finish_takeout to execute before reading metrics.
        tokio::time::sleep(Duration::from_millis(20)).await;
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
    let c1 = CancelToken::new();
    let c1_trig = c1.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        c1_trig.cancel();
    });
    let r1 = engine.acquire_takeout(cfg_default.clone(), &c1).await;
    assert!(r1.expect_err("r1 canceled during delay").is_canceled());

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
async fn disk_full_and_finalize_rename_failure_preserve_part_and_surface_error() {
    // 1. Verify ENOSPC (errno 28) maps to typed EngineError::DiskFull with path context.
    let enospc_err = std::io::Error::from_raw_os_error(28);
    let mapped = EngineError::from_io_with_path("/mnt/full/target.bin", enospc_err);
    assert!(
        matches!(
            mapped,
            EngineError::DiskFull { ref path, .. } if path == "/mnt/full/target.bin"
        ),
        "expected DiskFull, got {mapped:?}"
    );

    // 2. Real finalize rename failure: make out_dir read-only (0o555) AFTER `.part` is opened
    // and chunks are written, so `BoundedDiskWriter::finalize` `std::fs::rename` fails cleanly.
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(1_048_576, 0x7a);
    let loc = cluster.seed_file(7701, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(80)))
        .await;
    let (tmp, engine, backend) = setup_engine(
        &cluster,
        AppConfig {
            threads: 1,
            ..AppConfig::default()
        },
    )
    .await;

    let out_dir = tmp.path().join("finalize_fail_out");
    std::fs::create_dir_all(&out_dir).expect("mkdir out");

    let task_id = TransferId::new();
    let mut rx = engine.subscribe();
    let mut rx_watch = engine.subscribe();
    let out_dir_watch = out_dir.clone();
    let faults_clone = cluster.faults.clone();
    tokio::spawn(async move {
        while let Ok(ev) = rx_watch.recv().await {
            if let EngineEvent::TransferProgress(snap) = ev
                && snap.task_id == task_id
                && snap.bytes_done >= 524_288
            {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &out_dir_watch,
                        std::fs::Permissions::from_mode(0o555),
                    );
                }
                #[cfg(not(unix))]
                {
                    let blocker = out_dir_watch.join("blocked_target.bin");
                    if std::fs::write(&blocker, b"readonly").is_ok()
                        && let Ok(meta) = std::fs::metadata(&blocker)
                    {
                        let mut perms = meta.permissions();
                        perms.set_readonly(true);
                        let _ = std::fs::set_permissions(&blocker, perms);
                    }
                }
                faults_clone.update(|f| f.chunk_delay = None).await;
                break;
            }
        }
    });

    let err = engine
        .run_download(
            KernelDownloadRequest {
                task_id: Some(task_id),
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("blocked_target.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("blocked_target.bin"),
                create_base_dir: false,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("finalize rename inside 0o555 directory must fail");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&out_dir, std::fs::Permissions::from_mode(0o755));
    }
    #[cfg(not(unix))]
    {
        let blocker = out_dir.join("blocked_target.bin");
        if let Ok(meta) = std::fs::metadata(&blocker) {
            let mut perms = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(&blocker, perms);
        }
        let _ = std::fs::remove_file(&blocker);
    }

    assert!(
        matches!(err, EngineError::PermissionDenied(_)),
        "expected EngineError::PermissionDenied on rename failure, got {err:?}"
    );

    // .part staging file and SQLite bitmap must remain intact, and task must be Failed.
    let task = engine
        .get_task(task_id)
        .await
        .expect("get task")
        .expect("task exists");
    assert_eq!(task.state, TransferState::Failed);
    let part_path = task.staging_path.expect("staging_path recorded");
    assert!(
        part_path.exists(),
        ".part file must be preserved on rename failure"
    );
    let bitmap = engine
        .storage()
        .get_resume_bitmap(task_id)
        .await
        .expect("bitmap")
        .expect("bitmap exists");
    assert!(bitmap.completed_bytes() > 0);

    let mut saw_failed_event = false;
    while let Ok(ev) = rx.try_recv() {
        if let EngineEvent::TaskStateChanged {
            task_id: tid,
            to: TransferState::Failed,
            ..
        } = ev
            && tid == task_id
        {
            saw_failed_event = true;
        }
    }
    assert!(saw_failed_event, "expected TaskStateChanged(Failed) event");

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn cancellation_cleans_staging_and_releases_pool_slots() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x5c);
    let loc = cluster.seed_file(7702, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(80)))
        .await;

    let (tmp, engine, backend) = setup_engine(
        &cluster,
        AppConfig {
            threads: 1,
            ..AppConfig::default()
        },
    )
    .await;
    let out_dir = tmp.path().join("cancel_out");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    // 1. Download cancel with pause_on_cancel = false transitions to Canceled and releases pool slots.
    let tid = TransferId::new();
    let cancel = engine.cancel_token();
    let c_trig = cancel.clone();
    let mut rx = engine.subscribe();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if let EngineEvent::TransferProgress(snap) = ev
                && snap.task_id == tid
                && snap.bytes_done >= 524_288
            {
                c_trig.cancel();
                break;
            }
        }
    });
    let err = engine
        .run_download(
            KernelDownloadRequest {
                task_id: Some(tid),
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("cancel_me.bin".into()),
                    mime_type: None,
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("cancel_me.bin"),
                create_base_dir: false,
                overwrite: true,
                restart: false,
                pause_on_cancel: false,
                takeout: None,
            },
            cancel,
        )
        .await
        .expect_err("canceled");
    assert!(err.is_canceled());

    let task = engine
        .get_task(tid)
        .await
        .expect("get task")
        .expect("task exists");
    assert_eq!(task.state, TransferState::Canceled);
    let telemetry = engine.pool_metrics().await;
    assert_eq!(telemetry.total_in_flight, 0);

    // 2. Forward clone cancellation cleans up data_dir/staging completely.
    cluster
        .seed_channel(tdl_testkit::MockChannelSpec {
            id: 7703,
            access_hash: 770_333,
            title: "Restricted Src".into(),
            username: Some("restr7703".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: true,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(tdl_testkit::MockChannelSpec {
            id: 7704,
            access_hash: 770_444,
            title: "Dst".into(),
            username: Some("dst7704".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let fwd_loc = cluster.seed_file(7705, payload.clone()).await;
    cluster
        .seed_message(tdl_testkit::MockMessageSpec {
            id: 1,
            peer_id: 7703,
            grouped_id: None,
            text: "restricted media".into(),
            file_id: match fwd_loc {
                FileLocation::Document { id, .. } => id,
                _ => unreachable!(),
            },
            file_name: "restricted.bin".into(),
            dc_id: 1,
            file_ref: vec![0xaa, 0xbb, 0xcc, 0xdd],
        })
        .await;

    let fwd_cancel = engine.cancel_token();
    let fwd_trig = fwd_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        fwd_trig.cancel();
    });
    let fwd_err = engine
        .submit_forward(
            tdl_engine::ForwardOptions {
                from: vec!["https://t.me/restr7703/1".into()],
                to_expr: Some("\"dst7704\"".into()),
                mode: tdl_engine::ForwardMode::Clone,
                ..Default::default()
            },
            fwd_cancel,
        )
        .await
        .expect_err("forward canceled");
    assert!(fwd_err.is_canceled());

    assert!(
        engine.config().app.data_dir.starts_with(tmp.path()),
        "engine data_dir {:?} must be isolated under TempDir {:?}",
        engine.config().app.data_dir,
        tmp.path()
    );
    let staging_dir = engine.config().app.data_dir.join("staging");
    if staging_dir.exists() {
        let entries: Vec<_> = std::fs::read_dir(&staging_dir)
            .expect("read staging")
            .collect();
        assert!(
            entries.is_empty(),
            "data_dir/staging must be empty after forward cancel, found {entries:?}"
        );
    }
    assert_eq!(engine.pool_metrics().await.total_in_flight, 0);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn real_sigkill_mid_transfer_reconciles_wal_and_resumes_cleanly() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(3 * 1024 * 1024, 0x6b);
    let loc = cluster.seed_file(7801, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(90)))
        .await;

    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&data_dir).expect("mkdir state");
    std::fs::create_dir_all(&out_dir).expect("mkdir out");

    let session_json_path = tmp.path().join("session.json");
    let snapshot = cluster.build_client_session().export_snapshot();
    std::fs::write(
        &session_json_path,
        serde_json::to_vec(&snapshot).expect("serialize snapshot"),
    )
    .expect("write session.json");

    let loc_json_path = tmp.path().join("loc.json");
    std::fs::write(
        &loc_json_path,
        serde_json::to_vec(&loc).expect("serialize loc"),
    )
    .expect("write loc.json");

    let task_id = TransferId::new();
    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(exe)
        .args(["--exact", "sigkill_child_download_worker", "--nocapture"])
        .env("TDL_SIGKILL_CHILD", "1")
        .env("TDL_SIGKILL_DATA_DIR", &data_dir)
        .env("TDL_SIGKILL_OUT_DIR", &out_dir)
        .env("TDL_SIGKILL_SESSION_JSON", &session_json_path)
        .env("TDL_SIGKILL_LOC_JSON", &loc_json_path)
        .env("TDL_SIGKILL_TASK_ID", task_id.to_string())
        .env("TDL_SIGKILL_TOTAL_LEN", payload.len().to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn child worker");

    let stdout = child.stdout.take().expect("child stdout");
    let ready = tokio::task::spawn_blocking(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if line.trim() == "READY_FOR_SIGKILL" {
                return true;
            }
            line.clear();
        }
        false
    });

    let got_signal = tokio::time::timeout(Duration::from_secs(20), ready)
        .await
        .expect("child timed out before READY_FOR_SIGKILL")
        .expect("join reader");
    assert!(
        got_signal,
        "child exited before signaling READY_FOR_SIGKILL"
    );

    // Deliver genuine OS SIGKILL mid-transfer!
    child.kill().expect("SIGKILL child");
    let status = child.wait().expect("wait killed child");
    assert!(!status.success(), "killed child must not exit 0");

    // Reopen SQLite WAL + reconcile + resume to completion.
    cluster.faults.update(|f| f.chunk_delay = None).await;
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("reopen storage after SIGKILL");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let backend = Arc::new(
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect"),
    );
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    })
    .expect("cfg");
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("reopen engine");

    let report = engine.reconcile_on_startup().await.expect("reconcile");
    assert!(
        report.paused_interrupted.contains(&task_id),
        "interrupted task must transition to Paused on reconcile: {report:?}"
    );
    assert!(
        report.preserved_for_resume.contains(&task_id),
        "partial .part must be preserved for resume: {report:?}"
    );

    let res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: Some(task_id),
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("sigkill_resume.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("sigkill_resume.bin"),
                create_base_dir: false,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("resume after SIGKILL completes");

    assert!(
        res.resumed_bytes >= 524_288,
        "expected >=512KiB resumed bytes after SIGKILL, got {}",
        res.resumed_bytes
    );
    assert_eq!(
        Sha256::digest(std::fs::read(&res.destination).expect("read final")),
        Sha256::digest(&payload)
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn sigkill_child_download_worker() {
    if std::env::var("TDL_SIGKILL_CHILD").is_err() {
        return;
    }
    let data_dir = PathBuf::from(std::env::var("TDL_SIGKILL_DATA_DIR").expect("data_dir"));
    let out_dir = PathBuf::from(std::env::var("TDL_SIGKILL_OUT_DIR").expect("out_dir"));
    let session_bytes =
        std::fs::read(std::env::var("TDL_SIGKILL_SESSION_JSON").expect("session json"))
            .expect("read session");
    let snapshot: tdl_protocol::SessionSnapshot =
        serde_json::from_slice(&session_bytes).expect("parse session");
    let loc_bytes =
        std::fs::read(std::env::var("TDL_SIGKILL_LOC_JSON").expect("loc json")).expect("read loc");
    let loc: FileLocation = serde_json::from_slice(&loc_bytes).expect("parse loc");
    let task_id: TransferId = std::env::var("TDL_SIGKILL_TASK_ID")
        .expect("task_id")
        .parse()
        .expect("parse task_id");
    let total_len: u64 = std::env::var("TDL_SIGKILL_TOTAL_LEN")
        .expect("total_len")
        .parse()
        .expect("parse total_len");

    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let session = Arc::new(tdl_protocol::TdlSession::from_snapshot(snapshot));
    let backend = Arc::new(
        GrammersBackend::connect(session, BackendConfig::default())
            .await
            .expect("connect"),
    );
    let mut cfg = EngineConfig::from_app_config(AppConfig {
        data_dir,
        threads: 1,
        ..AppConfig::default()
    })
    .expect("cfg");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("open");

    let mut rx = engine.subscribe();
    let st_flush = engine.storage().clone();
    tokio::spawn(async move {
        use std::io::Write;
        while let Ok(ev) = rx.recv().await {
            if let EngineEvent::TransferProgress(snap) = ev
                && snap.bytes_done >= 524_288
            {
                let _ = st_flush.flush().await;
                println!("READY_FOR_SIGKILL");
                let _ = std::io::stdout().flush();
                break;
            }
        }
    });

    let _ = engine
        .run_download(
            KernelDownloadRequest {
                task_id: Some(task_id),
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("sigkill_resume.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(total_len),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("sigkill_resume.bin"),
                create_base_dir: false,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await;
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

#[tokio::test]
async fn reconcile_on_startup_skips_active_tasks_while_transfer_lock_held() {
    let cluster = MockTelegramCluster::start().await;
    let tmp = tempdir().expect("tmp");
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).expect("mkdir");

    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let backend = Arc::new(
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect"),
    );
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    })
    .expect("cfg");
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("open engine");

    let mut task = tdl_core::TransferTask::new(
        Namespace::default(),
        tdl_core::TransferKind::Download,
        8192,
        1_000,
    );
    let tid = task.id;
    engine.storage().upsert_task(&task).await.expect("upsert");
    task = engine
        .storage()
        .update_task_state(tid, TransferState::Running, None, None, 1_001)
        .await
        .expect("running");
    assert_eq!(task.state, TransferState::Running);

    let lock_path = data_dir.join("tdl.transfer.lock");
    let shared_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lock");
    shared_lock.lock_shared().expect("lock_shared");

    let report_locked = engine
        .reconcile_on_startup()
        .await
        .expect("reconcile while locked");
    assert!(report_locked.paused_interrupted.is_empty());
    let still_running = engine
        .get_task(tid)
        .await
        .expect("get task")
        .expect("exists");
    assert_eq!(still_running.state, TransferState::Running);

    drop(shared_lock);

    let report_unlocked = engine
        .reconcile_on_startup()
        .await
        .expect("reconcile after unlock");
    assert!(report_unlocked.paused_interrupted.contains(&tid));
    let paused = engine
        .get_task(tid)
        .await
        .expect("get task")
        .expect("exists");
    assert_eq!(paused.state, TransferState::Paused);

    let _ = engine.shutdown().await;
    backend.shutdown().await;
}

#[tokio::test]
async fn cdn_15mib_single_probe_deterministically_queries_remaining_hashes() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(1_572_864, 0xA7);
    let loc = cluster
        .seed_file(40_301, payload.clone())
        .await
        .with_dc_id(2);
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(40_301);
            f.partial_cdn_hashes_max_blocks = Some(8);
        })
        .await;

    let app = AppConfig {
        threads: 4,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;
    let out_dir = tmp.path().join("cdn_15mib");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    let res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("cdn_15mib.bin".into()),
                    mime_type: Some("application/octet-stream".into()),
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
                base_dir: out_dir,
                relative_path: PathBuf::from("cdn_15mib.bin"),
                create_base_dir: false,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("1.5 MiB CDN download should succeed");

    assert_eq!(
        Sha256::digest(std::fs::read(&res.destination).expect("read output")),
        Sha256::digest(&payload)
    );

    let dc2_media = cluster.dc2_media.metrics().await;
    assert_eq!(
        dc2_media.get_file_offsets,
        vec![0],
        "initial probe must issue upload.getFile exactly once at offset=0 before worker fan-out"
    );

    let dc2_primary = cluster.dc2_primary.metrics().await;
    assert_eq!(
        dc2_primary.get_cdn_file_hashes_offsets,
        vec![1_048_576],
        "chunk [1 MiB, 1.5 MiB) must deterministically query upload.getCdnFileHashes at 1 MiB"
    );

    let _ = engine.shutdown().await;
    backend.shutdown().await;
}
