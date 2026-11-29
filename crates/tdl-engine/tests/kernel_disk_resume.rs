use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, MediaDescriptor, Namespace, OriginRef, TransferId, TransferState};
use tdl_engine::{
    DiskIoConfig, EngineConfig, EngineError, EngineEvent, EngineHandle, KernelDownloadRequest,
    KernelUploadRequest,
};
use tdl_protocol::{BackendConfig, GrammersBackend, MtprotoBackend};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::MockTelegramCluster;
use tempfile::tempdir;
use tokio::task::JoinSet;

mod common;

use common::setup_engine;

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
