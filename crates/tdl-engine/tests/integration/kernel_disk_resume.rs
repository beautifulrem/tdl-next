use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, Namespace, TransferId, TransferKind, TransferState, TransferTask};
use tdl_engine::{
    CancelToken, DiskIoConfig, EngineConfig, EngineError, EngineEvent, EngineHandle,
    KernelUploadRequest,
};
use tdl_protocol::{FileLocation, LaneLease, ProtocolError};
use tdl_storage::{StorageHandle, StorageOptions};
use tdl_testkit::{InMemBackend, InMemHooks, MockTelegramCluster};
use tempfile::tempdir;
use tokio::sync::broadcast;
use tokio::task::JoinSet;

use crate::common::{
    download_request_for_file, open_engine, open_engine_in_dir, open_engine_with_config_in_dir,
    setup_engine, spawn_cancel_after_bytes,
};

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

    // Phase 1: Start download with threads=1 and cancel mid-transfer after >=1 chunk finishes.
    {
        let (engine, backend) = open_engine_in_dir(
            &cluster,
            &data_dir,
            AppConfig {
                threads: 1,
                ..AppConfig::default()
            },
        )
        .await;

        let cancel = engine.cancel_token();
        spawn_cancel_after_bytes(&engine, task_id, 524_288, cancel.clone());

        let err = engine
            .run_download(
                download_request_for_file(
                    Some(task_id),
                    out_dir.clone(),
                    "resume.bin",
                    payload.len() as u64,
                    loc.clone(),
                    true,
                    true,
                ),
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
        let (engine, backend) = open_engine_in_dir(&cluster, &data_dir, AppConfig::default()).await;

        let report = engine.reconcile_on_startup().await.expect("reconcile");
        assert!(
            report.preserved_for_resume.contains(&task_id),
            "expected preserved_for_resume, got {report:?}"
        );

        let res = engine
            .run_download(
                download_request_for_file(
                    Some(task_id),
                    out_dir.clone(),
                    "resume.bin",
                    payload.len() as u64,
                    loc.with_file_reference(Vec::new()),
                    true,
                    true,
                ),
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
async fn resuming_upload_with_a_different_path_sends_every_part() {
    use tdl_core::{TransferKind, TransferTask};

    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let replacement = tmp.path().join("replacement.bin");
    let payload = vec![0x94; 1_048_576];
    std::fs::write(&replacement, &payload).expect("write source");
    let mut task = TransferTask::new(
        Namespace::default(),
        TransferKind::Upload,
        payload.len() as u64,
        100,
    );
    task.destination = Some(tmp.path().join("original.bin"));
    task.bitmap.mark_range_done(0, 524_288);
    engine
        .storage()
        .upsert_task(&task)
        .await
        .expect("upsert task");
    let mtime_secs = std::fs::metadata(&replacement)
        .expect("metadata")
        .modified()
        .expect("mtime")
        .duration_since(UNIX_EPOCH)
        .expect("after epoch")
        .as_secs();
    let resume_state =
        serde_json::json!({ "file_id": 42, "part_size": 524_288, "mtime_secs": mtime_secs });
    engine
        .storage()
        .save_app_metadata(
            &format!("upload_state:{}", task.id),
            &resume_state.to_string(),
            101,
        )
        .await
        .expect("save resume state");
    let uploaded = engine
        .run_upload(
            KernelUploadRequest {
                task_id: Some(task.id),
                namespace: Namespace::default(),
                source_path: replacement.clone(),
                upload_name: "replacement.bin".into(),
                mime_type: "application/octet-stream".into(),
                is_photo: false,
                caption: String::new(),
                restart: false,
                pause_on_cancel: true,
            },
            engine.cancel_token(),
        )
        .await
        .expect("upload replacement");
    let (data, _) = cluster
        .get_uploaded_file(uploaded.descriptor.file_id)
        .await
        .expect("uploaded source");
    assert_eq!(data.len(), payload.len());
    assert_eq!(data, payload);
    assert_eq!(
        engine
            .get_task(task.id)
            .await
            .expect("load task")
            .expect("task")
            .destination,
        Some(replacement)
    );
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn resuming_upload_restarts_after_same_second_source_change() {
    let cluster = MockTelegramCluster::start().await;
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let cfg = EngineConfig {
        app: AppConfig {
            data_dir: data_dir.clone(),
            threads: 1,
            ..AppConfig::default()
        },
        max_chunk_retries: 0,
        ..EngineConfig::default()
    };
    let (engine, backend) = open_engine_with_config_in_dir(&cluster, &data_dir, cfg).await;
    let path = tmp.path().join("same-second.bin");
    let write_source = |payload: &[u8], millis| {
        let mut file = std::fs::File::create(&path).expect("open source for writing");
        file.write_all(payload).expect("write source");
        let mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_000) + Duration::from_millis(millis);
        file.set_times(std::fs::FileTimes::new().set_modified(mtime))
            .expect("set source mtime");
        file.metadata()
            .expect("source metadata")
            .modified()
            .expect("source mtime")
            .duration_since(UNIX_EPOCH)
            .expect("after epoch")
    };
    let old = vec![0x21; 2 * 524_288];
    let new = vec![0x79; old.len()];
    let old_time = write_source(&old, 100);
    let task_id = TransferId::new();
    let req = KernelUploadRequest {
        task_id: Some(task_id),
        namespace: Namespace::default(),
        source_path: path.clone(),
        upload_name: "same-second.bin".into(),
        mime_type: "application/octet-stream".into(),
        is_photo: false,
        caption: String::new(),
        restart: false,
        pause_on_cancel: true,
    };
    cluster
        .faults
        .update(|f| f.drop_tcp_after_save_part_requests = Some(1))
        .await;
    let err = engine
        .run_upload(req.clone(), engine.cancel_token())
        .await
        .expect_err("interrupt upload");
    assert!(matches!(err, EngineError::Protocol(_)));
    let task = engine
        .get_task(task_id)
        .await
        .expect("load task")
        .expect("persisted task");
    assert_eq!(task.bitmap.completed_bytes(), 524_288);
    let new_time = write_source(&new, 900);
    assert_eq!(old_time.as_secs(), new_time.as_secs());
    assert_ne!(
        old_time, new_time,
        "fixture requires subsecond filesystem timestamps"
    );
    let uploaded = engine
        .run_upload(req, engine.cancel_token())
        .await
        .expect("upload edited source");
    let (payload, _) = cluster
        .get_uploaded_file(uploaded.descriptor.file_id)
        .await
        .expect("uploaded file");
    assert_eq!(
        Sha256::digest(payload),
        Sha256::digest(&new),
        "old parts must not survive"
    );
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn upload_rejects_source_edited_during_transfer() {
    struct EditOnFirstLane {
        path: PathBuf,
        edited: AtomicBool,
    }

    #[async_trait]
    impl InMemHooks for EditOnFirstLane {
        async fn on_acquire_lane(&self, _dc_id: i32) -> Option<Result<LaneLease, ProtocolError>> {
            if !self.edited.swap(true, Ordering::AcqRel) {
                let mut file = std::fs::File::create(&self.path).expect("open source for editing");
                file.write_all(b"replacement").expect("replace contents");
                file.set_times(
                    std::fs::FileTimes::new()
                        .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_002)),
                )
                .expect("set modified time");
            }
            None
        }
    }

    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let path = tmp.path().join("source.bin");
    {
        let mut file = std::fs::File::create(&path).expect("write initial source");
        file.write_all(b"old payload")
            .expect("write initial source");
        file.set_times(
            std::fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        )
        .expect("set modified time");
    }
    // "old payload" and "replacement" must be equal-length fixtures.
    assert_eq!(b"old payload".len(), b"replacement".len());
    let mock = Arc::new(InMemBackend::with_hooks(
        1,
        Arc::new(EditOnFirstLane {
            path: path.clone(),
            edited: AtomicBool::new(false),
        }),
    ));
    let cfg = EngineConfig {
        app: AppConfig {
            data_dir: data_dir.clone(),
            threads: 1,
            ..AppConfig::default()
        },
        ..EngineConfig::default()
    };
    let engine = open_engine(&data_dir, cfg, &mock).await;
    let task_id = TransferId::new();
    let req = KernelUploadRequest {
        task_id: Some(task_id),
        namespace: Namespace::default(),
        source_path: path,
        upload_name: "source.bin".into(),
        mime_type: "application/octet-stream".into(),
        is_photo: false,
        caption: String::new(),
        restart: false,
        pause_on_cancel: true,
    };
    let err = engine
        .run_upload(req.clone(), engine.cancel_token())
        .await
        .expect_err("must not finalize an upload from a changed file");
    assert!(
        matches!(err, EngineError::Integrity(ref msg) if msg.contains("changed during upload")),
        "got {err:?}"
    );
    assert_eq!(
        engine
            .get_task(task_id)
            .await
            .expect("load task")
            .expect("task")
            .state,
        TransferState::Failed
    );
    let retry = engine
        .run_upload(req, engine.cancel_token())
        .await
        .expect("upload replacement");
    assert_eq!(
        retry.descriptor.md5_checksum,
        format!("{:x}", md5::compute(b"replacement"))
    );
    assert_eq!(
        mock.uploaded_parts(),
        2,
        "retry must resend the previously recorded part"
    );
    engine.shutdown().await.expect("shutdown");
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
            download_request_for_file(None, out_dir, "exists.bin", 4096, loc, false, true),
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
                pause_on_cancel: true,
            },
            engine.cancel_token(),
        )
        .await
        .expect("small upload");
    assert!(!up_small.descriptor.is_big);
    assert_eq!(
        up_small.descriptor.md5_checksum,
        format!("{:x}", md5::compute(&small_bytes))
    );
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
                pause_on_cancel: true,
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
async fn pause_does_not_undo_permanent_cancel_on_active_upload() {
    let cluster = MockTelegramCluster::start().await;
    let app = AppConfig {
        threads: 1,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;
    let src = tmp.path().join("cancel_up.bin");
    let data = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x71);
    std::fs::write(&src, &data).expect("write");

    let up_id = TransferId::new();
    let res = {
        let mut events = engine.subscribe();
        let upload = engine.run_upload(
            KernelUploadRequest {
                task_id: Some(up_id),
                namespace: Namespace::default(),
                source_path: src,
                upload_name: "cancel_up.bin".into(),
                mime_type: "application/octet-stream".into(),
                is_photo: false,
                caption: String::new(),
                restart: false,
                pause_on_cancel: true,
            },
            engine.cancel_token(),
        );
        tokio::pin!(upload);
        let started = async {
            loop {
                if matches!(events.recv().await.expect("engine event"), EngineEvent::TaskStateChanged { task_id, to: TransferState::Running, .. } if task_id == up_id)
                {
                    break;
                }
            }
        };
        tokio::select! {
            result = &mut upload => panic!("upload completed before cancellation: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(10), started) => result.expect("upload entered Running"),
        }
        engine.cancel_task(up_id).await.expect("cancel_task");
        engine
            .pause_task(up_id)
            .await
            .expect("pause_task after cancel");
        tokio::time::timeout(Duration::from_secs(10), &mut upload)
            .await
            .expect("upload observed cancellation")
    };
    assert!(matches!(res, Err(EngineError::Canceled)));
    let task = engine
        .get_task(up_id)
        .await
        .expect("get_task")
        .expect("task exists");
    assert_eq!(task.state, TransferState::Canceled);
    let resume_state = engine
        .storage()
        .get_app_metadata(&format!("upload_state:{up_id}"))
        .await
        .expect("get_app_metadata");
    assert_eq!(resume_state, None, "a canceled upload cannot resume");

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn cancel_all_stops_active_transfers_but_not_later_ones() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x4C);
    let loc = cluster.seed_file(5200, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;
    let app = AppConfig {
        threads: 1,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    // An active download is paused by cancel_all.
    let active_id = TransferId::new();
    let req = download_request_for_file(
        Some(active_id),
        out_dir.clone(),
        "active.bin",
        payload.len() as u64,
        loc.clone(),
        true,
        true,
    );
    let mut rx = engine.subscribe();
    let eng = engine.clone();
    let active = tokio::spawn(async move { eng.run_download(req, eng.cancel_token()).await });
    while let Ok(ev) = rx.recv().await {
        if matches!(ev, EngineEvent::TransferProgress(ref p) if p.task_id == active_id) {
            break;
        }
    }
    engine.cancel_all().await;
    let res = active.await.expect("join active");
    assert!(matches!(res, Err(EngineError::Canceled)), "got {res:?}");
    let task = engine
        .get_task(active_id)
        .await
        .expect("get_task")
        .expect("task exists");
    assert_eq!(task.state, TransferState::Paused);

    // Transfers started after cancel_all run normally, including a resume of the paused one.
    cluster.faults.update(|f| f.chunk_delay = None).await;
    let resumed = engine
        .run_download(
            download_request_for_file(
                Some(active_id),
                out_dir.clone(),
                "active.bin",
                payload.len() as u64,
                loc.clone(),
                true,
                true,
            ),
            engine.cancel_token(),
        )
        .await
        .expect("resume after cancel_all");
    assert_eq!(
        Sha256::digest(std::fs::read(&resumed.destination).expect("read resumed")),
        Sha256::digest(&payload)
    );
    let fresh = engine
        .run_download(
            download_request_for_file(
                None,
                out_dir,
                "fresh.bin",
                payload.len() as u64,
                loc,
                true,
                true,
            ),
            engine.cancel_token(),
        )
        .await
        .expect("new download after cancel_all");
    assert_eq!(fresh.total_bytes, payload.len() as u64);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn dropping_a_running_download_lets_cancel_task_reach_its_row() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x4D);
    let loc = cluster.seed_file(5201, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;
    let app = AppConfig {
        threads: 1,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    let id = TransferId::new();
    let req = download_request_for_file(
        Some(id),
        out_dir,
        "dropped.bin",
        payload.len() as u64,
        loc,
        true,
        true,
    );
    let mut rx = engine.subscribe();
    let eng = engine.clone();
    let running = tokio::spawn(async move { eng.run_download(req, eng.cancel_token()).await });
    while let Ok(ev) = rx.recv().await {
        if matches!(ev, EngineEvent::TransferProgress(ref p) if p.task_id == id) {
            break;
        }
    }
    // Aborting drops the transfer future mid-chunk, leaving its row Running.
    running.abort();
    assert!(running.await.is_err_and(|e| e.is_cancelled()));

    engine.cancel_task(id).await.expect("cancel_task");
    let task = engine.get_task(id).await.expect("get_task").expect("task");
    assert_eq!(task.state, TransferState::Canceled);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn duplicate_transfer_id_does_not_replace_active_download() {
    let cluster = MockTelegramCluster::start().await;
    let size = 1024 * 1024;
    let loc = cluster
        .seed_file(5202, MockTelegramCluster::deterministic_bytes(size, 0x4e))
        .await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let id = TransferId::new();
    let request = |name| {
        download_request_for_file(
            Some(id),
            tmp.path().to_path_buf(),
            name,
            size as u64,
            loc.clone(),
            true,
            true,
        )
    };
    let mut events = engine.subscribe();
    let mut original =
        Box::pin(engine.run_download(request("original.bin"), engine.cancel_token()));
    let started = async {
        loop {
            if matches!(events.recv().await.expect("engine event"), EngineEvent::TaskStateChanged { task_id, to: TransferState::Running, .. } if task_id == id)
            {
                break;
            }
        }
    };
    tokio::select! {
        result = &mut original => panic!("original transfer completed before the duplicate: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(10), started) => result.expect("original entered Running"),
    }

    let duplicate = tokio::time::timeout(
        Duration::from_secs(10),
        engine.run_download(request("duplicate.bin"), engine.cancel_token()),
    )
    .await
    .expect("duplicate transfer did not hang");
    assert!(
        matches!(duplicate, Err(EngineError::InvalidInput(ref message)) if message.contains("already has an active transfer")),
        "{duplicate:?}"
    );
    assert!(!tmp.path().join("duplicate.bin.part").exists());
    assert!(!tmp.path().join("duplicate.bin").exists());

    engine
        .pause_task(id)
        .await
        .expect("pause original transfer");
    assert!(
        tokio::time::timeout(Duration::from_secs(10), original)
            .await
            .expect("original observed cancellation")
            .expect_err("original transfer paused")
            .is_canceled()
    );
    let task = engine
        .get_task(id)
        .await
        .expect("load task")
        .expect("original task");
    assert_eq!(task.state, TransferState::Paused);
    assert_eq!(
        task.destination
            .as_deref()
            .and_then(|path| path.file_name()),
        Some(std::ffi::OsStr::new("original.bin"))
    );
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn active_download_reserves_destination_and_staging_paths() {
    let cluster = MockTelegramCluster::start().await;
    let payload = vec![0x4e; 8192];
    let loc = cluster.seed_file(5210, payload.clone()).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    for (first_name, second_name) in [
        ("clip.bin", "clip.bin.part"),
        ("movie.bin.part", "movie.bin"),
    ] {
        let first_id = TransferId::new();
        let second_id = TransferId::new();
        let request = |name: &str, id: TransferId| {
            download_request_for_file(
                Some(id),
                tmp.path().to_path_buf(),
                name,
                payload.len() as u64,
                loc.clone(),
                true,
                true,
            )
        };
        let mut events = engine.subscribe();
        let mut first =
            Box::pin(engine.run_download(request(first_name, first_id), engine.cancel_token()));
        let started = async {
            loop {
                if matches!(events.recv().await.expect("engine event"), EngineEvent::TaskStateChanged { task_id, to: TransferState::Running, .. } if task_id == first_id)
                {
                    break;
                }
            }
        };
        tokio::select! {
            result = &mut first => panic!("first download completed before collision check: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(10), started) => result.expect("first download entered Running"),
        }

        let second = tokio::time::timeout(
            Duration::from_secs(10),
            engine.run_download(request(second_name, second_id), engine.cancel_token()),
        )
        .await
        .expect("second download did not hang");
        assert!(
            matches!(second, Err(EngineError::InvalidInput(ref message)) if message.contains("already in use by an active download")),
            "{second:?}"
        );
        assert!(engine.get_task(second_id).await.expect("query").is_none());

        let result = tokio::time::timeout(Duration::from_secs(10), first)
            .await
            .expect("first download did not hang")
            .expect("first download");
        assert_eq!(std::fs::read(&result.destination).expect("read"), payload);
    }
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn transfer_ids_cannot_be_reused_across_namespaces_or_kinds() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    })
    .expect("engine config");
    let engine = open_engine(&data_dir, cfg, &Arc::new(InMemBackend::new(1))).await;
    let loc = FileLocation::Document {
        dc_id: 1,
        id: 5310,
        access_hash: 1,
        file_reference: vec![1, 2, 3],
        thumb_size: None,
    };
    let src = tmp.path().join("source.bin");
    std::fs::write(&src, vec![0x52; 8192]).expect("write source");
    let other = Namespace::new("other").expect("ns");

    for (stored_kind, stored_namespace, requested_kind, restart) in [
        (
            TransferKind::Download,
            other.clone(),
            TransferKind::Download,
            false,
        ),
        (TransferKind::Download, other, TransferKind::Download, true),
        (
            TransferKind::Upload,
            Namespace::default(),
            TransferKind::Download,
            true,
        ),
        (
            TransferKind::Download,
            Namespace::default(),
            TransferKind::Upload,
            true,
        ),
    ] {
        let task = TransferTask::new(stored_namespace, stored_kind, 8192, 100);
        engine
            .storage()
            .upsert_task(&task)
            .await
            .expect("seed task");

        let result = match requested_kind {
            TransferKind::Download => {
                let mut req = download_request_for_file(
                    Some(task.id),
                    tmp.path().to_path_buf(),
                    "out.bin",
                    8192,
                    loc.clone(),
                    true,
                    true,
                );
                req.restart = restart;
                engine
                    .run_download(req, engine.cancel_token())
                    .await
                    .map(|_| ())
            }
            TransferKind::Upload => engine
                .run_upload(
                    KernelUploadRequest {
                        task_id: Some(task.id),
                        namespace: Namespace::default(),
                        source_path: src.clone(),
                        upload_name: "source.bin".into(),
                        mime_type: "application/octet-stream".into(),
                        is_photo: false,
                        caption: String::new(),
                        restart,
                        pause_on_cancel: true,
                    },
                    engine.cancel_token(),
                )
                .await
                .map(|_| ()),
            _ => unreachable!(),
        };

        assert!(
            matches!(result, Err(EngineError::InvalidInput(ref message)) if message.contains("not a") && message.contains("namespace 'default'")),
            "{result:?}"
        );
        assert_eq!(
            engine.get_task(task.id).await.expect("load task"),
            Some(task)
        );
        assert!(!tmp.path().join("out.bin").exists());
        assert!(!tmp.path().join("out.bin.part").exists());
    }

    engine.shutdown().await.expect("shutdown");
}

type StateChange = (Option<TransferState>, TransferState, Option<String>);

/// Drains the state changes announced for `id` since the last call.
fn drain_state_changes(
    rx: &mut broadcast::Receiver<EngineEvent>,
    id: TransferId,
) -> Vec<StateChange> {
    let mut changes = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(EngineEvent::TaskStateChanged {
                task_id,
                from,
                to,
                reason,
                ..
            }) if task_id == id => changes.push((from, to, reason)),
            Ok(_) => {}
            Err(broadcast::error::TryRecvError::Empty) => return changes,
            Err(err) => panic!("event stream broke: {err}"),
        }
    }
}

/// Waits for the first progress of `id`, then runs `stop`.
async fn stop_after_first_progress(
    engine: &EngineHandle,
    id: TransferId,
    stop: impl AsyncFnOnce(),
) {
    let mut rx = engine.subscribe();
    while let Ok(ev) = rx.recv().await {
        if matches!(ev, EngineEvent::TransferProgress(ref p) if p.task_id == id) {
            break;
        }
    }
    stop().await;
}

#[tokio::test]
async fn task_state_events_follow_each_transition() {
    use TransferState::{Canceled, Completed, Failed, Paused, Queued, Running, WaitingRateLimit};

    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x5E);
    let loc = cluster.seed_file(5300, payload.clone()).await;
    let app = AppConfig {
        threads: 1,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir).expect("mkdir");
    let request = |id: TransferId, name: &str, location: FileLocation| {
        download_request_for_file(
            Some(id),
            out_dir.clone(),
            name,
            payload.len() as u64,
            location,
            true,
            true,
        )
    };
    let mut rx = engine.subscribe();
    let last_error = async |id| {
        let task = engine.get_task(id).await.expect("get_task").expect("task");
        task.last_error
    };
    let paused_by = |from| {
        (
            Some(from),
            Paused,
            Some("paused by cancellation".to_string()),
        )
    };
    let canceled_from = |from| (Some(from), Canceled, Some("canceled".to_string()));

    // Paused by cancellation, paused again (no change), resumed, then completed past a flood wait.
    let a = TransferId::new();
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;
    let token = CancelToken::new();
    let (res, ()) = tokio::join!(
        engine.run_download(request(a, "a.bin", loc.clone()), token.clone()),
        stop_after_first_progress(&engine, a, async || token.cancel()),
    );
    assert!(matches!(res, Err(EngineError::Canceled)), "got {res:?}");
    assert_eq!(
        last_error(a).await.as_deref(),
        Some("paused by cancellation")
    );
    engine.pause_task(a).await.expect("pause idle");
    engine.resume_task(a).await.expect("resume");
    assert_eq!(last_error(a).await, None);
    cluster
        .faults
        .update(|f| {
            f.chunk_delay = None;
            f.next_flood_wait = Some((1, false));
        })
        .await;
    engine
        .run_download(request(a, "a.bin", loc.clone()), engine.cancel_token())
        .await
        .expect("resumed download");
    assert_eq!(
        drain_state_changes(&mut rx, a),
        vec![
            (Some(Queued), Running, None),
            paused_by(Running),
            (Some(Paused), Queued, Some("resumed".to_string())),
            (Some(Queued), Running, None),
            (
                Some(Running),
                WaitingRateLimit,
                Some("flood wait 1s (premium=false)".to_string())
            ),
            (Some(WaitingRateLimit), Running, None),
            (Some(Running), Completed, None),
        ]
    );

    // Failed, then retried straight from Failed.
    let b = TransferId::new();
    let missing = FileLocation::Document {
        dc_id: 1,
        id: 5399,
        access_hash: 0,
        file_reference: vec![1, 2, 3],
        thumb_size: None,
    };
    let err = engine
        .run_download(request(b, "b.bin", missing), engine.cancel_token())
        .await
        .expect_err("missing file fails");
    assert_eq!(last_error(b).await, Some(err.to_string()));
    engine
        .run_download(request(b, "b.bin", loc.clone()), engine.cancel_token())
        .await
        .expect("retry after failure");
    assert_eq!(
        drain_state_changes(&mut rx, b),
        vec![
            (Some(Queued), Running, None),
            (Some(Running), Failed, Some(err.to_string())),
            (Some(Failed), Running, None),
            (Some(Running), Completed, None),
        ]
    );

    // Canceled while running, and canceled while paused.
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;
    let c = TransferId::new();
    let (res, ()) = tokio::join!(
        engine.run_download(request(c, "c.bin", loc.clone()), engine.cancel_token()),
        stop_after_first_progress(&engine, c, async || {
            engine.cancel_task(c).await.expect("cancel active");
        }),
    );
    assert!(matches!(res, Err(EngineError::Canceled)), "got {res:?}");
    assert_eq!(
        drain_state_changes(&mut rx, c),
        vec![(Some(Queued), Running, None), canceled_from(Running)]
    );
    let d = TransferId::new();
    let token = CancelToken::new();
    let (res, ()) = tokio::join!(
        engine.run_download(request(d, "d.bin", loc.clone()), token.clone()),
        stop_after_first_progress(&engine, d, async || token.cancel()),
    );
    assert!(matches!(res, Err(EngineError::Canceled)), "got {res:?}");
    engine.cancel_task(d).await.expect("cancel paused");
    assert_eq!(last_error(c).await.as_deref(), Some("canceled"));
    assert_eq!(last_error(d).await.as_deref(), Some("canceled"));
    assert_eq!(
        drain_state_changes(&mut rx, d),
        vec![
            (Some(Queued), Running, None),
            paused_by(Running),
            canceled_from(Paused),
        ]
    );

    // An upload reports the same lifecycle.
    cluster.faults.update(|f| f.chunk_delay = None).await;
    let src = tmp.path().join("e.bin");
    std::fs::write(&src, &payload).expect("write upload source");
    let e = TransferId::new();
    engine
        .run_upload(
            KernelUploadRequest {
                task_id: Some(e),
                namespace: Namespace::default(),
                source_path: src,
                upload_name: "e.bin".into(),
                mime_type: "application/octet-stream".into(),
                is_photo: false,
                caption: String::new(),
                restart: false,
                pause_on_cancel: true,
            },
            engine.cancel_token(),
        )
        .await
        .expect("upload");
    assert_eq!(
        drain_state_changes(&mut rx, e),
        vec![
            (Some(Queued), Running, None),
            (Some(Running), Completed, None)
        ]
    );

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
    let (engine, backend) = open_engine_with_config_in_dir(&cluster, &data_dir, cfg).await;

    // 1. Real BoundedDiskWriter slow-disk / bounded-queue backpressure download (8 workers, queue=2, cap=512 KiB)
    let out_dir = tmp.path().join("bounded_dl");
    let mut bounded_req = download_request_for_file(
        None,
        out_dir,
        "bounded_4m.bin",
        payload.len() as u64,
        loc,
        true,
        true,
    );
    bounded_req.create_base_dir = true;
    let dl_res = engine
        .run_download(bounded_req, engine.cancel_token())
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
        .finalize(true, None)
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
        let cfg1 = EngineConfig {
            app: AppConfig {
                data_dir: data_dir.clone(),
                threads: 1,
                ..AppConfig::default()
            },
            max_chunk_retries: 0,
            ..EngineConfig::default()
        };
        let (eng1, backend1) = open_engine_with_config_in_dir(&cluster, &data_dir, cfg1).await;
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
                    pause_on_cancel: true,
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
        let (eng2, backend2) = open_engine_in_dir(&cluster, &data_dir, AppConfig::default()).await;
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
                    pause_on_cancel: true,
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

#[tokio::test]
async fn paused_download_does_not_reuse_progress_for_replaced_attachment() {
    let cluster = MockTelegramCluster::start().await;
    let old = vec![0x37; 1024 * 1024];
    let replacement = vec![0x9a; old.len()];
    let original = cluster.seed_file(5101, old.clone()).await;
    let new_location = cluster.seed_file(5102, replacement.clone()).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mut task = TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        old.len() as u64,
        100,
    );
    let mut req = download_request_for_file(
        Some(task.id),
        tmp.path().to_path_buf(),
        "edited.bin",
        old.len() as u64,
        original,
        true,
        true,
    );
    let paths =
        tdl_engine::resolve_download_paths(&req.base_dir, &req.relative_path, task.id, false)
            .expect("paths");
    task.media = Some(req.media.clone());
    task.destination = Some(paths.final_path.as_path().to_path_buf());
    task.staging_path = Some(paths.part_path.as_path().to_path_buf());
    task.state = TransferState::Paused;
    let prefix = &old[..512 * 1024];
    std::fs::write(paths.part_path.as_path(), prefix).expect("stage old prefix");
    task.bitmap.mark_range_done(0, prefix.len() as u64);
    engine
        .storage()
        .upsert_task_with_crc(&task, Some(tdl_storage::compute_part_header_crc32(prefix)))
        .await
        .expect("seed paused download");
    req.media.location = new_location;
    let result = engine
        .run_download(req, engine.cancel_token())
        .await
        .expect("download replacement");
    assert_eq!(
        Sha256::digest(std::fs::read(&result.destination).expect("read file")),
        Sha256::digest(&replacement),
        "old attachment bytes must not survive"
    );
    assert_eq!(result.resumed_bytes, 0);
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn cancel_task_cancels_idle_failed_task_and_cleans_staging() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let backend = Arc::new(tdl_testkit::InMemBackend::new(1));
    let engine = open_engine(
        &data_dir,
        EngineConfig::from_app_config(AppConfig {
            data_dir: data_dir.clone(),
            ..AppConfig::default()
        })
        .expect("cfg"),
        &backend,
    )
    .await;

    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    let paths = tdl_engine::resolve_download_paths(
        tmp.path(),
        std::path::Path::new("failed.bin"),
        task.id,
        false,
    )
    .expect("paths");
    std::fs::write(paths.part_path.as_path(), b"stale partial").expect("write .part");
    task.destination = Some(paths.final_path.as_path().to_path_buf());
    task.staging_path = Some(paths.part_path.as_path().to_path_buf());
    task.state = TransferState::Failed;
    task.last_error = Some("transient failure".into());
    engine.storage().upsert_task(&task).await.expect("seed");

    engine
        .cancel_task(task.id)
        .await
        .expect("canceling an idle Failed task must succeed");
    let got = engine
        .storage()
        .get_task(task.id)
        .await
        .expect("get_task")
        .expect("row");
    assert_eq!(got.state, TransferState::Canceled);
    assert!(
        !paths.part_path.as_path().exists(),
        "staging .part file must be removed on cancel"
    );
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn resume_task_rejects_active_tasks_and_preserves_completion() {
    let cluster = MockTelegramCluster::start().await;
    let payload = vec![0x6a; 16 * 1024];
    let loc = cluster.seed_file(5291, payload.clone()).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    let id = TransferId::new();
    let req = download_request_for_file(
        Some(id),
        tmp.path().to_path_buf(),
        "active-resume.bin",
        payload.len() as u64,
        loc,
        true,
        true,
    );
    let mut events = engine.subscribe();
    let mut running = Box::pin(engine.run_download(req, engine.cancel_token()));
    let entered_running = async {
        loop {
            if matches!(
                events.recv().await.expect("engine event"),
                EngineEvent::TaskStateChanged {
                    task_id,
                    to: TransferState::Running,
                    ..
                } if task_id == id
            ) {
                break;
            }
        }
    };
    tokio::select! {
        res = &mut running => panic!("download completed before resume check: {res:?}"),
        res = tokio::time::timeout(Duration::from_secs(10), entered_running) => {
            res.expect("download entered Running")
        }
    }

    let err = engine
        .resume_task(id)
        .await
        .expect_err("resuming an active download must be rejected");
    assert!(
        matches!(err, EngineError::InvalidState(tid, state) if tid == id && state.is_active()),
        "unexpected error: {err:?}"
    );

    let res = tokio::time::timeout(Duration::from_secs(10), running)
        .await
        .expect("download completed")
        .expect("download succeeded cleanly after rejected resume_task");
    assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
    assert_eq!(
        engine
            .get_task(id)
            .await
            .expect("get_task")
            .expect("row")
            .state,
        TransferState::Completed
    );

    // Also reject resuming an out-of-process active row (`Running` / `Resolving` / `WaitingRateLimit`).
    for active_state in [
        TransferState::Resolving,
        TransferState::Running,
        TransferState::WaitingRateLimit,
    ] {
        let mut foreign = TransferTask::new(Namespace::default(), TransferKind::Download, 1024, 10);
        foreign.state = active_state;
        engine
            .storage()
            .upsert_task(&foreign)
            .await
            .expect("seed foreign active");
        let err = engine
            .resume_task(foreign.id)
            .await
            .expect_err("foreign active task must not be downgraded to Queued");
        assert!(
            matches!(err, EngineError::InvalidState(tid, state) if tid == foreign.id && state == active_state),
            "unexpected error for {active_state:?}: {err:?}"
        );
        assert_eq!(
            engine
                .get_task(foreign.id)
                .await
                .expect("get_task")
                .expect("row")
                .state,
            active_state
        );
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn concurrent_cancel_and_run_download_keep_consistent_state_and_clean_staging() {
    let cluster = MockTelegramCluster::start().await;
    let payload = vec![0x5c; 8 * 1024];
    let loc = cluster.seed_file(5292, payload.clone()).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    for i in 0..16u32 {
        let mut task = TransferTask::new(
            Namespace::default(),
            TransferKind::Download,
            payload.len() as u64,
            100 + i64::from(i),
        );
        let name = format!("race-{i}.bin");
        let paths = tdl_engine::resolve_download_paths(
            tmp.path(),
            std::path::Path::new(&name),
            task.id,
            false,
        )
        .expect("paths");
        std::fs::write(paths.part_path.as_path(), b"partial").expect("seed .part");
        task.destination = Some(paths.final_path.as_path().to_path_buf());
        task.staging_path = Some(paths.part_path.as_path().to_path_buf());
        task.state = TransferState::Paused;
        engine
            .storage()
            .upsert_task(&task)
            .await
            .expect("seed paused");

        let req = download_request_for_file(
            Some(task.id),
            tmp.path().to_path_buf(),
            &name,
            payload.len() as u64,
            loc.clone(),
            true,
            false,
        );
        let cancel_fut = engine.cancel_task(task.id);
        let run_fut = engine.run_download(req, engine.cancel_token());
        let (cancel_res, run_res) = tokio::join!(cancel_fut, run_fut);

        let final_row = engine
            .get_task(task.id)
            .await
            .expect("get_task")
            .expect("row");
        match run_res {
            Ok(res) => {
                assert!(
                    cancel_res.is_ok()
                        || matches!(
                            cancel_res,
                            Err(EngineError::InvalidState(_, TransferState::Completed))
                        ),
                    "iteration {i}: unexpected cancel_task result when download completed: {cancel_res:?}"
                );
                assert_eq!(final_row.state, TransferState::Completed);
                assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
            }
            Err(EngineError::Canceled)
            | Err(EngineError::InvalidState(_, TransferState::Canceled)) => {
                cancel_res.expect("cancel_task must succeed when download was canceled");
                assert_eq!(final_row.state, TransferState::Canceled);
                assert!(
                    !paths.part_path.as_path().exists(),
                    "iteration {i}: canceled task must not leak staging .part"
                );
            }
            Err(EngineError::InvalidInput(msg)) if msg.contains("already in use") => {
                cancel_res.expect("cancel_task must succeed");
                assert_eq!(final_row.state, TransferState::Canceled);
                assert!(
                    !paths.part_path.as_path().exists(),
                    "iteration {i}: canceled task must not leak staging .part"
                );
            }
            Err(other) => panic!("iteration {i}: unexpected run_download error: {other:?}"),
        }
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn pre_canceled_run_download_returns_canceled_without_creating_dir_or_colliding() {
    let cluster = MockTelegramCluster::start().await;
    let payload = vec![0x71; 16 * 1024];
    let loc = cluster.seed_file(5293, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(120)))
        .await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    // 1) Pre-canceled download with `create_base_dir: true` must not create `base_dir`.
    let missing_dir = tmp.path().join("never-created");
    let pre_cancel = CancelToken::new();
    pre_cancel.cancel();
    let mut pre_req = download_request_for_file(
        None,
        missing_dir.clone(),
        "skip.bin",
        payload.len() as u64,
        loc.clone(),
        true,
        true,
    );
    pre_req.create_base_dir = true;
    let pre_err = engine
        .run_download(pre_req, pre_cancel.clone())
        .await
        .expect_err("pre-canceled download must return Canceled");
    assert!(pre_err.is_canceled(), "expected Canceled, got {pre_err:?}");
    assert!(
        !missing_dir.exists(),
        "pre-canceled run_download must not create base_dir"
    );

    // 2) Pre-canceled download sharing an active `task_id` must return Canceled, not InvalidInput.
    let active_id = TransferId::new();
    let mut events = engine.subscribe();
    let mut running = Box::pin(engine.run_download(
        download_request_for_file(
            Some(active_id),
            tmp.path().to_path_buf(),
            "live.bin",
            payload.len() as u64,
            loc.clone(),
            true,
            true,
        ),
        engine.cancel_token(),
    ));
    let entered_running = async {
        loop {
            if matches!(
                events.recv().await.expect("event"),
                EngineEvent::TaskStateChanged {
                    task_id,
                    to: TransferState::Running,
                    ..
                } if task_id == active_id
            ) {
                break;
            }
        }
    };
    tokio::select! {
        res = &mut running => panic!("download finished before overlap check: {res:?}"),
        res = tokio::time::timeout(Duration::from_secs(10), entered_running) => {
            res.expect("entered Running")
        }
    }

    let overlap_err = engine
        .run_download(
            download_request_for_file(
                Some(active_id),
                tmp.path().to_path_buf(),
                "live.bin",
                payload.len() as u64,
                loc,
                true,
                true,
            ),
            pre_cancel,
        )
        .await
        .expect_err("pre-canceled overlap must return Canceled");
    assert!(
        overlap_err.is_canceled(),
        "expected Canceled on pre-canceled overlap, got {overlap_err:?}"
    );

    let finished = tokio::time::timeout(Duration::from_secs(10), running)
        .await
        .expect("live download finished")
        .expect("live download ok");
    assert_eq!(std::fs::read(&finished.destination).expect("read"), payload);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn persisted_active_task_is_rejected_without_unlinking_part_or_mutating_state() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    })
    .expect("engine config");
    let engine = open_engine(&data_dir, cfg, &Arc::new(InMemBackend::new(1))).await;
    let payload = MockTelegramCluster::deterministic_bytes(16 * 1024, 0x4E);
    let loc = FileLocation::Document {
        dc_id: 1,
        id: 88_901,
        access_hash: 1,
        file_reference: vec![1, 2, 3],
        thumb_size: None,
    };

    let dl_id = TransferId::new();
    let dl_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");
    let paths =
        tdl_engine::resolve_download_paths(&dl_dir, std::path::Path::new("live.bin"), dl_id, false)
            .expect("paths");
    std::fs::write(paths.part_path.as_path(), &payload[..4096]).expect("seed live part");

    // Simulate another live process holding a `Running` download row in SQLite.
    let mut active_dl = tdl_core::TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        payload.len() as u64,
        100,
    );
    active_dl.id = dl_id;
    active_dl.state = TransferState::Running;
    active_dl.destination = Some(paths.final_path.as_path().to_path_buf());
    active_dl.staging_path = Some(paths.part_path.as_path().to_path_buf());
    engine
        .storage()
        .upsert_task(&active_dl)
        .await
        .expect("seed active dl");

    for restart in [false, true] {
        let mut req = download_request_for_file(
            Some(dl_id),
            dl_dir.clone(),
            "live.bin",
            payload.len() as u64,
            loc.clone(),
            true,
            true,
        );
        req.restart = restart;
        let err = engine
            .run_download(req, engine.cancel_token())
            .await
            .expect_err("persisted active download must fail closed");
        assert!(
            matches!(err, EngineError::InvalidInput(_)),
            "restart={restart}: expected InvalidInput, got {err:?}"
        );
        assert!(
            paths.part_path.as_path().exists(),
            "restart={restart}: live .part must not be unlinked"
        );
        assert_eq!(
            engine
                .get_task(dl_id)
                .await
                .expect("get")
                .expect("row")
                .state,
            TransferState::Running
        );
    }

    // Also verify persisted `WaitingRateLimit` upload row rejects both normal and `--restart` runs.
    let up_id = TransferId::new();
    let src_path = tmp.path().join("up.bin");
    std::fs::write(&src_path, &payload).expect("write src");
    let mut active_up = tdl_core::TransferTask::new(
        Namespace::default(),
        TransferKind::Upload,
        payload.len() as u64,
        100,
    );
    active_up.id = up_id;
    active_up.state = TransferState::WaitingRateLimit;
    active_up.destination = Some(src_path.clone());
    engine
        .storage()
        .upsert_task(&active_up)
        .await
        .expect("seed active up");

    for restart in [false, true] {
        let err = engine
            .run_upload(
                KernelUploadRequest {
                    task_id: Some(up_id),
                    namespace: Namespace::default(),
                    source_path: src_path.clone(),
                    upload_name: "up.bin".into(),
                    mime_type: "application/octet-stream".into(),
                    is_photo: false,
                    caption: String::new(),
                    restart,
                    pause_on_cancel: true,
                },
                engine.cancel_token(),
            )
            .await
            .expect_err("persisted active upload must fail closed");
        assert!(
            matches!(err, EngineError::InvalidInput(_)),
            "upload restart={restart}: expected InvalidInput, got {err:?}"
        );
        assert_eq!(
            engine
                .get_task(up_id)
                .await
                .expect("get")
                .expect("row")
                .state,
            TransferState::WaitingRateLimit
        );
    }

    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn unclaimed_transfer_cancel_does_not_mutate_foreign_or_active_tasks() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    })
    .expect("engine config");
    let engine = open_engine(&data_dir, cfg, &Arc::new(InMemBackend::new(1))).await;
    let payload = MockTelegramCluster::deterministic_bytes(64 * 1024, 0xA9);
    let loc = FileLocation::Document {
        dc_id: 1,
        id: 9114,
        access_hash: 1,
        file_reference: vec![1, 2, 3],
        thumb_size: None,
    };

    let dl_dir = tmp.path().join("unclaimed_dl");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");

    // Hold an exclusive transfer lock so `run_download` registers in `active_tasks`
    // and deterministically blocks BEFORE `init_or_resume_download_task` claims the row.
    let lock_path = engine
        .storage()
        .db_path()
        .with_file_name("tdln.transfer.lock");
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lock file");
    lock_file.try_lock().expect("acquire exclusive lock");

    // 1. Persisted active (`Running`) row with live `.part` (e.g. another process).
    let active_id = TransferId::new();
    let active_paths = tdl_engine::resolve_download_paths(
        &dl_dir,
        std::path::Path::new("active.bin"),
        active_id,
        true,
    )
    .expect("active paths");
    std::fs::write(active_paths.part_path.as_path(), &payload[..4096]).expect("write active part");
    let mut active_task = tdl_core::TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        payload.len() as u64,
        100,
    );
    active_task.id = active_id;
    active_task.state = TransferState::Running;
    active_task.destination = Some(active_paths.final_path.as_path().to_path_buf());
    active_task.staging_path = Some(active_paths.part_path.as_path().to_path_buf());
    engine
        .storage()
        .upsert_task(&active_task)
        .await
        .expect("seed active");

    // 1a. Caller cancel token firing before claim must leave row Running and `.part` intact.
    let c1 = engine.cancel_token().child_token();
    let mut req1 = download_request_for_file(
        Some(active_id),
        dl_dir.clone(),
        "active.bin",
        payload.len() as u64,
        loc.clone(),
        true,
        false,
    );
    req1.pause_on_cancel = false;
    let h1 = tokio::spawn({
        let eng = engine.clone();
        let tok = c1.clone();
        async move { eng.run_download(req1, tok).await }
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    c1.cancel();
    assert!(matches!(
        h1.await.expect("join1"),
        Err(EngineError::Canceled)
    ));
    assert_eq!(
        engine
            .get_task(active_id)
            .await
            .expect("get1")
            .expect("row1")
            .state,
        TransferState::Running
    );
    assert!(active_paths.part_path.as_path().exists());

    // 1b. Concurrent `cancel_task(active_id)` setting `force_cancel_terminal` before claim
    //     must ALSO refuse to cancel the persisted active row or unlink its `.part`.
    let req2 = download_request_for_file(
        Some(active_id),
        dl_dir.clone(),
        "active.bin",
        payload.len() as u64,
        loc.clone(),
        true,
        false,
    );
    let h2 = tokio::spawn({
        let eng = engine.clone();
        async move { eng.run_download(req2, eng.cancel_token()).await }
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    engine
        .cancel_task(active_id)
        .await
        .expect("cancel_task returns Ok when signaling registered runner");
    assert!(matches!(
        h2.await.expect("join2"),
        Err(EngineError::Canceled)
    ));
    assert_eq!(
        engine
            .get_task(active_id)
            .await
            .expect("get2")
            .expect("row2")
            .state,
        TransferState::Running,
        "unclaimed forced cancel must not mutate a persisted active row"
    );
    assert!(
        active_paths.part_path.as_path().exists(),
        "unclaimed forced cancel must not unlink another process's active .part"
    );

    // 2. Idle `Queued` row blocked on lock:
    //    - explicit `pause_task` settles `Queued -> Paused` while keeping `.part`.
    //    - caller cancel (even with pause_on_cancel=false) leaves it Paused and keeps `.part`.
    //    - explicit `cancel_task` transitions idle `Paused -> Canceled` and removes `.part`.
    let paused_id = TransferId::new();
    let paused_paths = tdl_engine::resolve_download_paths(
        &dl_dir,
        std::path::Path::new("paused.bin"),
        paused_id,
        true,
    )
    .expect("paused paths");
    std::fs::write(paused_paths.part_path.as_path(), &payload[..4096]).expect("write paused part");
    let mut paused_task = tdl_core::TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        payload.len() as u64,
        100,
    );
    paused_task.id = paused_id;
    paused_task.state = TransferState::Queued;
    paused_task.destination = Some(paused_paths.final_path.as_path().to_path_buf());
    paused_task.staging_path = Some(paused_paths.part_path.as_path().to_path_buf());
    engine
        .storage()
        .upsert_task(&paused_task)
        .await
        .expect("seed queued");

    let req_pause = download_request_for_file(
        Some(paused_id),
        dl_dir.clone(),
        "paused.bin",
        payload.len() as u64,
        loc.clone(),
        true,
        false,
    );
    let h_pause = tokio::spawn({
        let eng = engine.clone();
        async move { eng.run_download(req_pause, eng.cancel_token()).await }
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    engine
        .pause_task(paused_id)
        .await
        .expect("explicit pause_task on blocked idle queued task");
    assert!(matches!(
        h_pause.await.expect("join_pause"),
        Err(EngineError::Canceled)
    ));
    assert_eq!(
        engine
            .get_task(paused_id)
            .await
            .expect("get_pause")
            .expect("row_pause")
            .state,
        TransferState::Paused,
        "explicit pause_task on blocked idle Queued task must settle to Paused"
    );
    assert!(paused_paths.part_path.as_path().exists());

    let c3 = engine.cancel_token().child_token();
    let mut req3 = download_request_for_file(
        Some(paused_id),
        dl_dir.clone(),
        "paused.bin",
        payload.len() as u64,
        loc.clone(),
        true,
        false,
    );
    req3.pause_on_cancel = false;
    let h3 = tokio::spawn({
        let eng = engine.clone();
        let tok = c3.clone();
        async move { eng.run_download(req3, tok).await }
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    c3.cancel();
    assert!(matches!(
        h3.await.expect("join3"),
        Err(EngineError::Canceled)
    ));
    assert_eq!(
        engine
            .get_task(paused_id)
            .await
            .expect("get3")
            .expect("row3")
            .state,
        TransferState::Paused,
        "unclaimed caller cancel must not turn an idle Paused task into Canceled"
    );
    assert!(paused_paths.part_path.as_path().exists());

    let req4 = download_request_for_file(
        Some(paused_id),
        dl_dir.clone(),
        "paused.bin",
        payload.len() as u64,
        loc,
        true,
        false,
    );
    let h4 = tokio::spawn({
        let eng = engine.clone();
        async move { eng.run_download(req4, eng.cancel_token()).await }
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    engine
        .cancel_task(paused_id)
        .await
        .expect("explicit cancel_task on blocked idle paused task");
    assert!(matches!(
        h4.await.expect("join4"),
        Err(EngineError::Canceled)
    ));
    assert_eq!(
        engine
            .get_task(paused_id)
            .await
            .expect("get4")
            .expect("row4")
            .state,
        TransferState::Canceled,
        "explicit cancel_task on genuinely idle Paused task must still cancel it"
    );
    assert!(
        !paused_paths.part_path.as_path().exists(),
        "explicit cancel_task on idle Paused task must remove its .part"
    );

    let _ = lock_file.unlock();
    drop(lock_file);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn pause_task_pauses_running_transfer_even_when_pause_on_cancel_is_false() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0xB7);
    let loc = cluster.seed_file(9115, payload.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.chunk_delay = Some(Duration::from_millis(80));
            f.upload_delay = Some(Duration::from_millis(80));
        })
        .await;
    let (tmp, engine, backend) = setup_engine(
        &cluster,
        AppConfig {
            threads: 1,
            ..AppConfig::default()
        },
    )
    .await;

    // 1. Download with `pause_on_cancel: false` paused via `pause_task` must settle to Paused
    //    and preserve `.part` so it can be resumed.
    let dl_id = TransferId::new();
    let dl_dir = tmp.path().join("pause_dl");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");
    let mut dl_req = download_request_for_file(
        Some(dl_id),
        dl_dir.clone(),
        "keep_part.bin",
        payload.len() as u64,
        loc,
        true,
        false,
    );
    dl_req.pause_on_cancel = false;

    let mut rx = engine.subscribe();
    let dl_handle = tokio::spawn({
        let eng = engine.clone();
        async move { eng.run_download(dl_req, eng.cancel_token()).await }
    });
    while let Ok(ev) = rx.recv().await {
        if matches!(ev, EngineEvent::TransferProgress(ref p) if p.task_id == dl_id && p.bytes_done > 0)
        {
            break;
        }
    }
    engine.pause_task(dl_id).await.expect("pause download");
    assert!(matches!(
        dl_handle.await.expect("join dl"),
        Err(EngineError::Canceled)
    ));
    let dl_row = engine
        .get_task(dl_id)
        .await
        .expect("get dl")
        .expect("dl row");
    assert_eq!(dl_row.state, TransferState::Paused);
    assert!(
        dl_row
            .staging_path
            .as_deref()
            .is_some_and(std::path::Path::exists),
        "pause_task must preserve .part even when pause_on_cancel is false"
    );

    // 2. Upload with `pause_on_cancel: false` paused via `pause_task` must settle to Paused
    //    and preserve `upload_state:{id}`.
    let up_id = TransferId::new();
    let src_path = tmp.path().join("keep_upload.bin");
    std::fs::write(&src_path, &payload).expect("write src");
    let up_req = KernelUploadRequest {
        task_id: Some(up_id),
        namespace: Namespace::default(),
        source_path: src_path,
        upload_name: "keep_upload.bin".into(),
        mime_type: "application/octet-stream".into(),
        is_photo: false,
        caption: String::new(),
        restart: false,
        pause_on_cancel: false,
    };
    let up_handle = tokio::spawn({
        let eng = engine.clone();
        async move { eng.run_upload(up_req, eng.cancel_token()).await }
    });
    while let Ok(ev) = rx.recv().await {
        if matches!(ev, EngineEvent::TransferProgress(ref p) if p.task_id == up_id && p.bytes_done > 0)
        {
            break;
        }
    }
    engine.pause_task(up_id).await.expect("pause upload");
    assert!(matches!(
        up_handle.await.expect("join up"),
        Err(EngineError::Canceled)
    ));
    let up_row = engine
        .get_task(up_id)
        .await
        .expect("get up")
        .expect("up row");
    assert_eq!(up_row.state, TransferState::Paused);
    assert!(
        engine
            .storage()
            .get_app_metadata(&format!("upload_state:{up_id}"))
            .await
            .expect("get upload_state")
            .is_some(),
        "pause_task must preserve upload_state even when pause_on_cancel is false"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn canceled_slot_waiter_does_not_cancel_or_unlink_concurrently_claimed_task() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0xD4);
    let loc1 = cluster.seed_file(9116, payload.clone()).await;
    let loc2 = cluster.seed_file(9117, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(80)))
        .await;
    let (tmp, engine, backend) = setup_engine(
        &cluster,
        AppConfig {
            limit: 1,
            threads: 1,
            ..AppConfig::default()
        },
    )
    .await;

    let dl_dir = tmp.path().join("slot_race");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");

    // Occupy the sole global task slot with `blocker_id`.
    let blocker_id = TransferId::new();
    let mut rx = engine.subscribe();
    let blocker_cancel = engine.cancel_token().child_token();
    let blocker_req = download_request_for_file(
        Some(blocker_id),
        dl_dir.clone(),
        "blocker.bin",
        payload.len() as u64,
        loc1,
        true,
        false,
    );
    let blocker = tokio::spawn({
        let eng = engine.clone();
        let tok = blocker_cancel.clone();
        async move { eng.run_download(blocker_req, tok).await }
    });
    while let Ok(ev) = rx.recv().await {
        if matches!(ev, EngineEvent::TransferProgress(ref p) if p.task_id == blocker_id && p.bytes_done > 0)
        {
            break;
        }
    }

    // Seed an idle Paused task `target_id` with a `.part` file.
    let target_id = TransferId::new();
    let target_paths = tdl_engine::resolve_download_paths(
        &dl_dir,
        std::path::Path::new("target.bin"),
        target_id,
        true,
    )
    .expect("target paths");
    std::fs::write(target_paths.part_path.as_path(), &payload[..4096]).expect("write part");
    let mut target_row = tdl_core::TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        payload.len() as u64,
        100,
    );
    target_row.id = target_id;
    target_row.state = TransferState::Paused;
    target_row.destination = Some(target_paths.final_path.as_path().to_path_buf());
    target_row.staging_path = Some(target_paths.part_path.as_path().to_path_buf());
    engine
        .storage()
        .upsert_task(&target_row)
        .await
        .expect("seed target");

    // Start `waiter` for `target_id` with `pause_on_cancel = false`; it passes precheck and blocks
    // on `acquire_task_slot` (BEFORE claiming in SQLite).
    let waiter_cancel = engine.cancel_token().child_token();
    let mut waiter_req = download_request_for_file(
        Some(target_id),
        dl_dir.clone(),
        "target.bin",
        payload.len() as u64,
        loc2,
        true,
        false,
    );
    waiter_req.pause_on_cancel = false;
    let waiter = tokio::spawn({
        let eng = engine.clone();
        let tok = waiter_cancel.clone();
        async move { eng.run_download(waiter_req, tok).await }
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Simulate another process atomically claiming `target_id` into Running while `waiter` waits
    // for a slot, then cancel `waiter` (and even fire `cancel_task`).
    let mut external_claim = target_row.clone();
    external_claim.state = TransferState::Running;
    engine
        .storage()
        .upsert_task(&external_claim)
        .await
        .expect("external claim running");

    waiter_cancel.cancel();
    assert!(matches!(
        waiter.await.expect("join waiter"),
        Err(EngineError::Canceled)
    ));
    assert_eq!(
        engine
            .get_task(target_id)
            .await
            .expect("get target")
            .expect("target row")
            .state,
        TransferState::Running,
        "canceled slot-waiter must not mutate another process's Running task"
    );
    assert!(
        target_paths.part_path.as_path().exists(),
        "canceled slot-waiter must not unlink another process's active .part"
    );

    blocker_cancel.cancel();
    let _ = blocker.await;
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
