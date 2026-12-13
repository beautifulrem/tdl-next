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
    engine.cancel_all();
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
async fn active_transfer_blocks_only_its_own_namespace_logout() {
    #[derive(Default)]
    struct Gate {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait]
    impl InMemHooks for Gate {
        async fn on_acquire_lane(&self, _dc_id: i32) -> Option<Result<LaneLease, ProtocolError>> {
            self.entered.notify_one();
            self.release.notified().await;
            None
        }
    }
    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("state");
    let gate = Arc::new(Gate::default());
    let backend = Arc::new(InMemBackend::with_hooks(1, gate.clone()));
    let config = EngineConfig::from_app_config(AppConfig {
        data_dir: dir.clone(),
        ..Default::default()
    })
    .expect("config");
    let engine = open_engine(&dir, config.clone(), &backend).await;
    let other = open_engine(&dir, config, &backend).await;
    let work = Namespace::new("work").expect("work");
    other
        .storage()
        .upsert_namespace_profile(tdl_storage::NamespaceRecord::new(
            work.clone(),
            "builtin",
            None,
            1,
            100,
        ))
        .await
        .expect("seed");
    std::fs::create_dir(tmp.path().join("out")).expect("output directory");
    let id = TransferId::new();
    let req = download_request_for_file(
        Some(id),
        tmp.path().join("out"),
        "file.bin",
        4096,
        FileLocation::Document {
            dc_id: 1,
            id: 15,
            access_hash: 1,
            file_reference: vec![1],
            thumb_size: None,
        },
        true,
        true,
    );
    let cancel = engine.cancel_token();
    let worker = tokio::spawn({
        let engine = engine.clone();
        let cancel = cancel.clone();
        async move { engine.run_download(req, cancel).await }
    });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("lane");
    other
        .logout(Some(&work))
        .await
        .expect("unrelated namespace");
    let logout = other.logout(None).await;
    cancel.cancel();
    gate.release.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("settle")
        .expect("join");
    assert!(
        matches!(logout, Err(EngineError::InvalidInput(ref msg)) if msg.contains("transfer")),
        "{logout:?}"
    );
    assert!(other.get_task(id).await.expect("query").is_some());
    other.logout(None).await.expect("idle namespace");
    other.shutdown().await.expect("shutdown");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn dropping_before_the_claim_reply_retires_the_committed_task() {
    let cluster = MockTelegramCluster::start().await;
    let loc = cluster.seed_file(5202, vec![42; 4096]).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let id = TransferId::new();
    let req = download_request_for_file(
        Some(id),
        tmp.path().to_owned(),
        "claim.bin",
        4096,
        loc,
        true,
        true,
    );
    let mut events = engine.subscribe();
    let mut running = Box::pin(engine.run_download(req, engine.cancel_token()));
    let mut barrier = rusqlite::Connection::open(engine.storage().db_path()).expect("open barrier");
    // Prevent a commit inside the poll itself. After releasing the writer,
    // flush every queued operation before deciding whether to poll again.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            std::future::poll_fn(|cx| {
                let _barrier = barrier
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .expect("hold writer");
                assert!(running.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            engine.storage().flush().await.expect("drain writer");
            if let Some(task) = engine.get_task(id).await.expect("read claim") {
                assert_eq!(task.state, TransferState::Running);
                break;
            }
        }
    })
    .await
    .expect("claim commit");
    drop(barrier);
    while let Ok(ev) = events.try_recv() {
        assert!(!matches!(ev, EngineEvent::TaskAdded { task_id, .. } if task_id == id));
    }
    drop(running);
    engine
        .cancel_task(id)
        .await
        .expect("cancel after interrupted claim");
    let task = engine
        .get_task(id)
        .await
        .expect("read task")
        .expect("claimed task");
    assert_eq!(task.state, TransferState::Canceled);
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
async fn concurrent_downloads_do_not_alias_legacy_staging_names() {
    let cluster = MockTelegramCluster::start().await;
    let payload_a = vec![0x4e; 8192];
    let payload_b = vec![0x6f; 8192];
    let loc_a = cluster.seed_file(5210, payload_a.clone()).await;
    let loc_b = cluster.seed_file(5211, payload_b.clone()).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    for (first_name, second_name) in [
        ("clip.bin", "clip.bin.part"),
        ("movie.bin.part", "movie.bin"),
    ] {
        let first_id = TransferId::new();
        let second_id = TransferId::new();
        let first_request = download_request_for_file(
            Some(first_id),
            tmp.path().to_path_buf(),
            first_name,
            payload_a.len() as u64,
            loc_a.clone(),
            true,
            true,
        );
        let second_request = download_request_for_file(
            Some(second_id),
            tmp.path().to_path_buf(),
            second_name,
            payload_b.len() as u64,
            loc_b.clone(),
            true,
            true,
        );
        let (first, second) = tokio::join!(
            engine.run_download(first_request, engine.cancel_token()),
            engine.run_download(second_request, engine.cancel_token()),
        );
        let first = first.expect("first download");
        let second = second.expect("second download");
        assert_eq!(
            std::fs::read(&first.destination).expect("read first"),
            payload_a
        );
        assert_eq!(
            std::fs::read(&second.destination).expect("read second"),
            payload_b
        );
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
            Some(task.clone())
        );
        let out_paths = tdl_engine::resolve_download_paths(
            tmp.path(),
            std::path::Path::new("out.bin"),
            task.id,
            false,
        )
        .expect("out paths");
        assert!(!tmp.path().join("out.bin").exists());
        assert!(!out_paths.part_path.as_path().exists());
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

#[tokio::test]
#[cfg(unix)]
async fn cancel_preserves_staging_under_a_replaced_parent() {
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
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 4096, 100);
    let paths = tdl_engine::resolve_download_paths(
        tmp.path(),
        std::path::Path::new("sub/out.bin"),
        task.id,
        false,
    )
    .expect("paths");
    paths
        .part_path
        .create_parent_dirs_checked()
        .expect("parents");
    let part = paths.part_path.as_path();
    std::fs::write(part, b"paused").expect("stage");
    task.destination = Some(paths.final_path.as_path().to_owned());
    task.staging_path = Some(part.to_owned());
    task.state = TransferState::Paused;
    engine.storage().upsert_task(&task).await.expect("seed");
    let other = tmp.path().join("other");
    std::fs::create_dir(&other).expect("other");
    let victim = other.join(part.file_name().expect("name"));
    std::fs::write(&victim, b"keep").expect("write");
    std::fs::rename(tmp.path().join("sub"), tmp.path().join("moved")).expect("move");
    std::os::unix::fs::symlink(other, tmp.path().join("sub")).expect("replace parent");
    engine.cancel_task(task.id).await.expect("cancel");
    assert_eq!(std::fs::read(victim).expect("other file remains"), b"keep");
    engine.shutdown().await.expect("shutdown");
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
        // Pause/cancel must also never mutate a persisted active row owned by another process.
        for result in [
            engine.pause_task(foreign.id).await,
            engine.cancel_task(foreign.id).await,
        ] {
            assert!(
                matches!(result, Err(EngineError::InvalidState(tid, state)) if tid == foreign.id && state == active_state),
                "foreign task control: {result:?}"
            );
        }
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
