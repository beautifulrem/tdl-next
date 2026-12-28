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
    setup_engine, spawn_cancel_after_bytes, upload_request,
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
        let (engine, backend) =
            open_engine_in_dir(&cluster, &data_dir, crate::common::single_worker()).await;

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
        let req = upload_request(Some(id), source, "parts.bin");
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
                caption: "small".into(),
                ..upload_request(None, small_src, "small_up.bin")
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
                caption: "big".into(),
                ..upload_request(None, big_src, "big_up.bin")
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
                upload_request(Some(up_id), up_src.clone(), "resume_up.bin"),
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
                upload_request(Some(up_id), up_src, "resume_up.bin"),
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

async fn seed_staged_ranges(
    state_dir: &std::path::Path,
    out_dir: &std::path::Path,
    filename: &str,
    task_id: TransferId,
    loc: &FileLocation,
    payload: &[u8],
    ranges: &[(u64, u64)],
) -> PathBuf {
    let total_size = payload.len() as u64;
    let req = download_request_for_file(
        Some(task_id),
        out_dir.to_path_buf(),
        filename,
        total_size,
        loc.clone(),
        true,
        true,
    );
    let paths =
        tdl_engine::resolve_download_paths(&req.base_dir, &req.relative_path, task_id, false)
            .expect("resolve download paths");
    let part_path = paths.part_path.as_path().to_path_buf();
    let final_path = paths.final_path.as_path().to_path_buf();
    let mut staged = vec![0u8; payload.len()];
    for &(start, end) in ranges {
        staged[start as usize..end as usize]
            .copy_from_slice(&payload[start as usize..end as usize]);
    }
    std::fs::write(&part_path, &staged).expect("write staged .part");

    let header_end = total_size.min(4096);
    let header_covered = ranges
        .iter()
        .any(|&(start, end)| start == 0 && end >= header_end);
    let header_crc = header_covered
        .then(|| tdl_storage::compute_part_header_crc32(&payload[..header_end as usize]));

    let storage = StorageHandle::open(StorageOptions::in_data_dir(state_dir))
        .await
        .expect("open storage");
    let mut task = TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        total_size,
        100,
    );
    task.id = task_id;
    task.state = TransferState::Paused;
    task.media = Some(req.media);
    task.destination = Some(final_path);
    task.staging_path = Some(part_path.clone());
    storage
        .upsert_task_with_crc(&task, header_crc)
        .await
        .expect("upsert paused task");
    for (idx, &(start, end)) in ranges.iter().enumerate() {
        let mut cursor = start;
        while cursor < end {
            let chunk_end = (cursor + 524_288).min(end);
            let slice = &payload[cursor as usize..chunk_end as usize];
            let crc = (cursor == 0 && chunk_end >= header_end)
                .then_some(header_crc)
                .flatten();
            storage
                .mark_download_chunk_done(task_id, total_size, cursor, slice, crc, 101 + idx as i64)
                .await
                .expect("mark staged chunk");
            cursor = chunk_end;
        }
    }
    storage.flush().await.expect("flush staged");
    storage.shutdown().await.expect("shutdown staged");
    part_path
}

#[tokio::test]
async fn exact_4_5mib_resume_skips_first_chunk_flush_and_duplicate_rpcs() {
    const SIZE: usize = 16 << 20;
    const RESUME_BYTES: u64 = 9 * 524_288; // 4.5 MiB

    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(SIZE, 0x3e);
    let loc = cluster.seed_file(5201, payload.clone()).await;

    let tmp = tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    let task_id = TransferId::new();
    let part_path = seed_staged_ranges(
        &state_dir,
        &out_dir,
        "exact_16mib.bin",
        task_id,
        &loc,
        &payload,
        &[(0, RESUME_BYTES)],
    )
    .await;

    // Open with a long bitmap_flush_interval so only explicit flushes trigger during the 23-chunk
    // resume; without the redundant first-chunk header flush, only the final completion flush runs.
    let mut storage_opts = StorageOptions::in_data_dir(&state_dir);
    storage_opts.bitmap_flush_interval = Duration::from_secs(60);
    storage_opts.bitmap_flush_batch_size = 64;
    let storage = StorageHandle::open(storage_opts)
        .await
        .expect("open storage");
    let secrets = tdl_storage::SecretStore::open(
        &state_dir,
        tdl_storage::SecretBackendMode::EncryptedFileOnly,
    )
    .expect("open secrets");
    let backend = Arc::new(
        tdl_protocol::GrammersBackend::connect(
            cluster.build_client_session(),
            tdl_protocol::BackendConfig {
                max_lanes_per_dc: 4,
                ..tdl_protocol::BackendConfig::default()
            },
        )
        .await
        .expect("connect backend"),
    );
    let mut app = AppConfig {
        threads: 4,
        pool_size: 4,
        ..AppConfig::default()
    };
    app.data_dir = state_dir.clone();
    let cfg = EngineConfig::from_app_config(app).expect("engine config");
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("open engine");

    let report = engine.reconcile_on_startup().await.expect("reconcile");
    assert!(report.preserved_for_resume.contains(&task_id));

    let (bytes_before, recs_before) = cluster.get_file_metrics().await;
    let flushes_before = engine.storage().metrics().total_bitmap_flushes;

    let mut req = download_request_for_file(
        Some(task_id),
        out_dir.clone(),
        "exact_16mib.bin",
        SIZE as u64,
        loc,
        true,
        true,
    );
    req.restart = false;
    let res = engine
        .run_download(req, engine.cancel_token())
        .await
        .expect("resumed download");
    let flushes_during_resume = engine
        .storage()
        .metrics()
        .total_bitmap_flushes
        .saturating_sub(flushes_before);
    let row = engine
        .get_task(task_id)
        .await
        .expect("get task")
        .expect("task row");
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;

    let (bytes_after, recs_after) = cluster.get_file_metrics().await;
    assert_eq!(
        bytes_after,
        recs_after.iter().map(|r| r.served_len as u64).sum::<u64>()
    );
    let (drained, records) = cluster.finish_get_file_phase().await;
    assert_eq!(drained, bytes_after);
    assert_eq!(records, recs_after);
    assert_eq!(cluster.get_file_metrics().await, (0, Vec::new()));
    let phase_recs = &recs_after[recs_before.len()..];
    let mut seen = std::collections::HashSet::new();
    let duplicate_rpcs = phase_recs.iter().filter(|r| !seen.insert(r.offset)).count();

    assert_eq!(res.resumed_bytes, RESUME_BYTES);
    assert_eq!(bytes_after - bytes_before, SIZE as u64 - RESUME_BYTES);
    assert_eq!(phase_recs.len(), 23, "remaining 11.5 MiB is 23 x 512 KiB");
    assert_eq!(
        duplicate_rpcs, 0,
        "exact resume must have zero duplicate RPCs"
    );
    assert_eq!(
        flushes_during_resume, 1,
        "resumed download must not trigger an immediate first-chunk header flush"
    );
    assert_eq!(row.state, TransferState::Completed);
    assert!(
        !part_path.exists(),
        ".part file must be removed on completion"
    );
    let on_disk = std::fs::read(&res.destination).expect("read final");
    assert_eq!(on_disk, payload, "resumed file must match byte-for-byte");
    assert_eq!(Sha256::digest(&on_disk), Sha256::digest(&payload));
}

#[tokio::test]
async fn resume_boundary_chunk_shapes_and_corrupted_chunk_recovery() {
    const SIZE: usize = 4 << 20;
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(SIZE, 0x6b);
    let loc = cluster.seed_file(5202, payload.clone()).await;

    struct BoundaryCase<'a> {
        name: &'a str,
        ranges: &'a [(u64, u64)],
        corrupt_mid_chunk: bool,
    }
    let cases = [
        BoundaryCase {
            name: "exact_aligned",
            ranges: &[(0, 1 << 20)],
            corrupt_mid_chunk: false,
        },
        BoundaryCase {
            name: "plus_4kib",
            ranges: &[(0, (1 << 20) + 4096)],
            corrupt_mid_chunk: false,
        },
        BoundaryCase {
            name: "unaligned_1234",
            ranges: &[(0, (1 << 20) + 1234)],
            corrupt_mid_chunk: false,
        },
        BoundaryCase {
            name: "middle_hole",
            ranges: &[(0, 524_288), (1 << 20, 2 << 20)],
            corrupt_mid_chunk: false,
        },
        BoundaryCase {
            name: "corrupted_chunk",
            ranges: &[(0, 2 << 20)],
            corrupt_mid_chunk: true,
        },
    ];

    for BoundaryCase {
        name,
        ranges,
        corrupt_mid_chunk,
    } in cases
    {
        let tmp = tempdir().expect("tempdir");
        let state_dir = tmp.path().join("state");
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).expect("mkdir");

        let task_id = TransferId::new();
        let part_path = seed_staged_ranges(
            &state_dir,
            &out_dir,
            &format!("{name}.bin"),
            task_id,
            &loc,
            &payload,
            ranges,
        )
        .await;

        if corrupt_mid_chunk {
            // Flip a byte inside chunk 2 (offset 1 MiB) while leaving the 4 KiB header intact.
            let mut bytes = std::fs::read(&part_path).expect("read part");
            bytes[1 << 20] ^= 0xFF;
            std::fs::write(&part_path, &bytes).expect("write corrupted part");
        }

        let (engine, backend) =
            open_engine_in_dir(&cluster, &state_dir, AppConfig::default()).await;
        let report = engine.reconcile_on_startup().await.expect("reconcile");
        assert!(
            report.preserved_for_resume.contains(&task_id),
            "{name}: expected preserved_for_resume, got {report:?}"
        );

        let (bytes_before, _) = cluster.get_file_metrics().await;
        let mut req = download_request_for_file(
            Some(task_id),
            out_dir.clone(),
            &format!("{name}.bin"),
            SIZE as u64,
            loc.clone(),
            true,
            true,
        );
        req.restart = false;
        let res = engine
            .run_download(req, engine.cancel_token())
            .await
            .expect("resume boundary case");
        let row = engine
            .get_task(task_id)
            .await
            .expect("get task")
            .expect("task row");
        engine.shutdown().await.expect("shutdown");
        backend.shutdown().await;

        let (bytes_after, _) = cluster.get_file_metrics().await;
        if corrupt_mid_chunk {
            assert_eq!(
                res.resumed_bytes,
                (2 << 20) - 524_288,
                "corrupted chunk must be evicted from resumed bitmap and re-downloaded"
            );
            assert_eq!(bytes_after - bytes_before, (2 << 20) + 524_288);
        }
        assert_eq!(row.state, TransferState::Completed, "{name}");
        assert!(!part_path.exists(), "{name}: .part must be removed");
        let on_disk = std::fs::read(&res.destination).expect("read final");
        assert_eq!(on_disk, payload, "{name}: byte-for-byte mismatch");
    }
}

mod active_transfers;
mod cancellation;
mod events;
mod legacy_staging;
mod upload;
