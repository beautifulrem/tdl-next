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

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let before = engine.get_task(task_id).await.expect("task").expect("row");
            let part = before.staging_path.as_ref().expect("part");
            let perms = std::fs::metadata(part).expect("meta").permissions();
            std::fs::set_permissions(part, std::fs::Permissions::from_mode(0o000))
                .expect("deny read");
            if std::fs::File::open(part).is_err() {
                // An unreadable .part must fail the resume instead of being replaced.
                let result = engine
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
                        engine.cancel_token(),
                    )
                    .await;
                assert!(
                    matches!(result, Err(EngineError::PermissionDenied(_))),
                    "{result:?}"
                );
                let after = engine.get_task(task_id).await.expect("task").expect("row");
                assert_eq!(after.bitmap, before.bitmap);
                assert_eq!(after.state, before.state);
            }
            std::fs::set_permissions(part, perms).expect("restore");
        }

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
        // Simulate a task persisted by the legacy `<final>.part` naming scheme.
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
    check_discarded_upload_state("original.bin", true).await;
}

#[tokio::test]
async fn resuming_a_legacy_upload_without_a_source_digest_sends_every_part() {
    check_discarded_upload_state("replacement.bin", false).await;
}

async fn check_discarded_upload_state(saved_name: &str, has_digest: bool) {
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
    task.destination = Some(tmp.path().join(saved_name));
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
    let mut resume_state =
        serde_json::json!({ "file_id": 42, "part_size": 524_288, "mtime_secs": mtime_secs });
    if has_digest {
        let mut digest = Sha256::new();
        for part in payload.chunks(524_288) {
            digest.update(Sha256::digest(part));
        }
        resume_state["parts_sha256"] = serde_json::json!(digest.finalize().to_vec());
    }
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
async fn paused_upload_reports_a_part_queued_during_a_flood_transition() {
    check_paused_chunk_progress(TransferKind::Upload).await;
}

#[tokio::test]
async fn paused_download_reports_a_chunk_queued_during_the_header_flush() {
    check_paused_chunk_progress(TransferKind::Download).await;
}

async fn check_paused_chunk_progress(kind: TransferKind) {
    struct Lanes {
        ready: tokio::sync::Barrier,
        uploading: bool,
        flood_first: AtomicBool,
        flood: tokio::sync::Notify,
        succeed: tokio::sync::Notify,
    }
    #[async_trait]
    impl InMemHooks for Lanes {
        async fn on_acquire_lane(&self, _: i32) -> Option<Result<LaneLease, ProtocolError>> {
            if !self.uploading {
                self.ready.wait().await;
                self.succeed.notified().await;
            }
            None
        }

        async fn on_save_file_part(
            &self,
            _: &LaneLease,
            _: i64,
            _: i32,
            _: &[u8],
        ) -> Option<Result<(), ProtocolError>> {
            // Both requests must be in flight before either responds. A lane
            // acquired after the flood would wait before sending a new part.
            let should_flood = self.flood_first.swap(false, Ordering::AcqRel);
            self.ready.wait().await;
            if should_flood {
                self.flood.notified().await;
                Some(Err(ProtocolError::FloodWait {
                    seconds: 30,
                    premium: false,
                }))
            } else {
                self.succeed.notified().await;
                None
            }
        }
    }

    let uploading = kind == TransferKind::Upload;
    let threads = if uploading { 2 } else { 1 };
    let lanes = Arc::new(Lanes {
        ready: tokio::sync::Barrier::new(threads + 1),
        uploading,
        flood_first: AtomicBool::new(uploading),
        flood: tokio::sync::Notify::new(),
        succeed: tokio::sync::Notify::new(),
    });
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: data_dir.clone(),
        threads,
        part_size: 65_536,
        ..Default::default()
    })
    .expect("config");
    let bytes = Arc::new(vec![7; 131_072]);
    let backend =
        Arc::new(InMemBackend::with_hooks(1, lanes.clone()).with_shared_payload(bytes.clone()));
    let engine = open_engine(&data_dir, cfg, &backend).await;
    let id = TransferId::new();
    let cancel = engine.cancel_token();
    let mut transfer = Box::pin(async {
        if !uploading {
            let req = download_request_for_file(
                Some(id),
                tmp.path().to_owned(),
                "parts.bin",
                bytes.len() as u64,
                backend.doc_location(1),
                false,
                true,
            );
            return engine.run_download(req, cancel.clone()).await.map(drop);
        }
        let source = tmp.path().join("parts.bin");
        std::fs::write(&source, bytes.as_slice()).expect("source");
        let req = KernelUploadRequest {
            task_id: Some(id),
            namespace: Namespace::default(),
            source_path: source,
            upload_name: "parts.bin".into(),
            mime_type: "application/octet-stream".into(),
            is_photo: false,
            caption: String::new(),
            restart: false,
            pause_on_cancel: true,
        };
        engine.run_upload(req, cancel.clone()).await.map(drop)
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            _ = lanes.ready.wait() => {}
            res = transfer.as_mut() => panic!("transfer finished before lanes were ready: {res:?}"),
        }
        // Delay the first download's header flush or the upload's rate-limit
        // transition. The successful worker can still queue a range.
        let db = rusqlite::Connection::open(engine.storage().db_path()).expect("db");
        db.execute_batch("BEGIN IMMEDIATE").expect("hold writer");
        if uploading {
            lanes.flood.notify_one();
            while engine.pool_metrics().await.active_cooldowns.is_empty() {
                tokio::task::yield_now().await;
            }
        }
        lanes.succeed.notify_one();
        while engine.storage().metrics().pending_overlay_bitmaps == 0 {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
        std::future::poll_fn(|cx| {
            assert!(transfer.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        db.execute_batch("ROLLBACK").expect("release writer");
    })
    .await
    .expect("interrupt queued chunk");
    assert!(transfer.await.expect_err("paused transfer").is_canceled());
    let task = engine.get_task(id).await.expect("read").expect("task");
    assert_eq!(task.state, TransferState::Paused);
    assert_eq!(task.bitmap.completed_bytes(), 65_536);
    if uploading {
        assert_eq!(backend.uploaded_parts(), 1);
        assert_eq!(backend.uploaded_bytes(), 65_536);
    }
    let snap = engine
        .snapshot()
        .await
        .tasks
        .into_iter()
        .find(|row| row.task_id == id)
        .expect("progress");
    assert_eq!(snap.state, TransferState::Paused);
    assert_eq!(snap.bytes_done, task.bitmap.completed_bytes());
    assert_eq!((snap.chunks_done, snap.total_chunks), (1, 2));
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn restarted_upload_failed_on_first_part_has_fresh_progress() {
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
    let path = tmp.path().join("restart.bin");
    let id = TransferId::new();
    let mut req = KernelUploadRequest {
        task_id: Some(id),
        namespace: Namespace::default(),
        source_path: path.clone(),
        upload_name: "restart.bin".into(),
        mime_type: "application/octet-stream".into(),
        is_photo: false,
        caption: String::new(),
        restart: false,
        pause_on_cancel: true,
    };
    std::fs::write(&path, [1; 4096]).expect("first upload");
    engine
        .run_upload(req.clone(), engine.cancel_token())
        .await
        .expect("complete first attempt");
    std::fs::write(&path, [2; 8192]).expect("replacement source");
    cluster
        .faults
        .update(|f| f.drop_tcp_after_save_part_requests = Some(0))
        .await;
    req.restart = true;
    engine
        .run_upload(req, engine.cancel_token())
        .await
        .expect_err("first chunk must fail");
    let task = engine.get_task(id).await.expect("read").expect("task");
    assert_eq!(task.state, TransferState::Failed);
    let live = engine
        .snapshot()
        .await
        .tasks
        .into_iter()
        .find(|s| s.task_id == id)
        .expect("snapshot");
    assert_eq!(live.state, task.state);
    assert_eq!((live.bytes_done, live.total_bytes), (0, 8192));
    assert_eq!(live.chunks_done, 0);
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn resuming_upload_restarts_after_same_second_source_change() {
    check_upload_source_replacement(900, 2 * 524_288).await;
}

#[tokio::test]
async fn resuming_upload_restarts_when_replacement_preserves_the_exact_timestamp() {
    check_upload_source_replacement(100, 2 * 524_288).await;
    check_upload_source_replacement(100, 11 * 1024 * 1024).await;
}

async fn check_upload_source_replacement(new_millis: u64, size: usize) {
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
    let old = vec![0x21; size];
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
    let new_time = write_source(&new, new_millis);
    assert_eq!(old_time.as_secs(), new_time.as_secs());
    assert_eq!(old_time == new_time, new_millis == 100);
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

mod active_transfers;
mod cancellation;
mod legacy_staging;
