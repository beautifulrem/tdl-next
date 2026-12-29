use super::*;
use crate::engine::{ClaimPhase, ClaimTracker};

fn download_req(
    task_id: TransferId,
    base_dir: PathBuf,
    file_name: &str,
    size: u64,
    loc: FileLocation,
) -> KernelDownloadRequest {
    KernelDownloadRequest {
        task_id: Some(task_id),
        namespace: Namespace::default(),
        media: MediaDescriptor {
            file_name: Some(file_name.to_string()),
            mime_type: Some("application/octet-stream".to_string()),
            size: Some(size),
            location: loc,
            origin: OriginRef::Unknown,
        },
        base_dir,
        relative_path: PathBuf::from(file_name),
        create_base_dir: true,
        overwrite: true,
        restart: false,
        pause_on_cancel: false,
        takeout: None,
    }
}

async fn wait_until(mut cond: impl FnMut() -> bool, what: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

#[tokio::test]
async fn retry_guard_releases_the_key_and_preserves_a_newer_record() {
    let tmp = tempdir().expect("tempdir");
    let engine = open_in_mem_engine(tmp.path(), AppConfig::default()).await;
    let [original, older, newer] = std::array::from_fn(|_| TransferId::new());
    let key = format!("upload_retry:{original}");
    let acquire = || engine.acquire_retry_key(key.clone(), original);
    {
        let guard = acquire().expect("first reservation");
        assert!(matches!(acquire(), Err(EngineError::InvalidInput(_))));
        engine
            .storage()
            .save_app_metadata(&key, &newer.to_string(), 10)
            .await
            .expect("replacement");
        guard.completed(older).await;
    }
    let read = async || {
        engine
            .storage()
            .get_app_metadata(&key)
            .await
            .expect("metadata")
    };
    assert_eq!(read().await, Some(newer.to_string()));
    acquire().expect("new reservation").completed(newer).await;
    assert_eq!(read().await, None);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn canceled_upload_stops_waiting_for_removal_recovery() {
    let tmp = tempdir().expect("tempdir");
    let engine = open_in_mem_engine(tmp.path(), AppConfig::default()).await;
    let lock = tdl_storage::open_secure_rw(&tmp.path().join("upload-rm.lock")).expect("lock file");
    lock.try_lock().expect("hold recovery lock");
    let source = tmp.path().join("source.bin");
    std::fs::write(&source, b"test").expect("source");
    let opts = crate::UploadOptions {
        paths: vec![source.clone()],
        chat: Some("bench".into()),
        ..Default::default()
    };
    let cancel = engine.cancel_token();
    // Poll the service through its first lock attempt before canceling.
    let mut summary = Default::default();
    let mut upload = Box::pin(crate::services::up::submit_upload(
        &engine,
        opts,
        cancel.clone(),
        None,
        &mut summary,
    ));
    tokio::select! {
        biased;
        result = &mut upload => panic!("upload bypassed recovery lock: {result:?}"),
        () = std::future::ready(()) => {}
    }
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), upload)
        .await
        .expect("cancel must wake the waiter while the lock is held");
    assert!(matches!(result, Err(EngineError::Canceled)), "{result:?}");
    assert_eq!(std::fs::read(source).expect("source"), b"test");
    drop(lock);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn canceled_runner_reports_a_failed_state_write() {
    let tmp = tempdir().expect("tempdir");
    let engine = open_in_mem_engine(tmp.path(), AppConfig::default()).await;
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    task.state = TransferState::Running;
    engine.storage().upsert_task(&task).await.expect("seed");
    let mut events = engine.subscribe();
    let claim = ClaimTracker::default();
    claim.mark_active();
    engine
        .storage()
        .clone()
        .shutdown()
        .await
        .expect("stop writer");
    for pause in [true, false] {
        let err = engine
            .inner
            .kernel
            .handle_transfer_cancel::<()>(&mut task, pause, &claim)
            .await
            .expect_err("writer unavailable");
        assert!(matches!(err, EngineError::Storage(_)), "{err:?}");
        assert_eq!(claim.phase(), ClaimPhase::Active);
        assert!(matches!(events.try_recv(), Ok(crate::EngineEvent::Error {
            task_id: Some(id), retryable: false, ..
        }) if id == task.id));
    }
}

#[tokio::test]
async fn resume_rejects_stale_clone_staging() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let engine = open_in_mem_engine(&data_dir, AppConfig::default()).await;

    // Clone forwards stage under data_dir/staging/clone_*; those temp dirs must never be
    // resurrected as resumable downloads, and resuming must not even create the dir.
    let base_dir = data_dir.join("staging").join("clone_123456");
    let loc = FileLocation::Document {
        dc_id: 1,
        id: 9114,
        access_hash: 1,
        file_reference: vec![1],
        thumb_size: None,
    };
    let req = download_req(TransferId::new(), base_dir.clone(), "clone.bin", 1024, loc);
    let err = engine
        .resume_download(req, engine.cancel_token())
        .await
        .expect_err("clone staging dir must not be resumable");
    assert!(
        matches!(&err, EngineError::InvalidInput(msg) if msg.contains("tdln fwd")),
        "unexpected error: {err:?}"
    );
    assert!(!base_dir.exists(), "clone staging dir must not be created");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn unclaimed_transfer_cancel_does_not_mutate_foreign_or_active_tasks() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let engine = open_in_mem_engine(&data_dir, AppConfig::default()).await;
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

    #[derive(Debug, Clone, Copy)]
    enum Action {
        CallerCancel,
        Pause,
        Cancel,
    }
    use Action::{CallerCancel, Cancel, Pause};
    use TransferState::{Canceled, Paused, Queued, Running};

    // Another process owns the Running row. Only the idle row may be paused
    // or canceled. A caller dropping out must preserve either row and its data.
    for (file, initial, steps) in [
        (
            "active.bin",
            Running,
            &[(CallerCancel, Running), (Cancel, Running)][..],
        ),
        (
            "paused.bin",
            Queued,
            &[(Pause, Paused), (CallerCancel, Paused), (Cancel, Canceled)][..],
        ),
    ] {
        let mut task = TransferTask::new(
            Namespace::default(),
            TransferKind::Download,
            payload.len() as u64,
            100,
        );
        let id = task.id;
        let paths = crate::resolve_download_paths(&dl_dir, Path::new(file), id, true)
            .expect("download paths");
        let part = paths.part_path.as_path();
        std::fs::write(part, &payload[..4096]).expect("write partial");
        task.state = initial;
        task.destination = Some(paths.final_path.as_path().to_path_buf());
        task.staging_path = Some(part.to_path_buf());
        engine
            .storage()
            .upsert_task(&task)
            .await
            .expect("seed task");

        for &(action, expected) in steps {
            let req = download_req(id, dl_dir.clone(), file, payload.len() as u64, loc.clone());
            let caller = engine.cancel_token();
            let runner = tokio::spawn({
                let engine = engine.clone();
                let token = caller.clone();
                async move { engine.run_download(req, token).await }
            });
            wait_until(
                || engine.is_task_active_in_process(id),
                "runner registration",
            )
            .await;
            match action {
                CallerCancel => caller.cancel(),
                Pause => engine.pause_task(id).await.expect("pause"),
                Cancel => engine.cancel_task(id).await.expect("cancel"),
            }
            assert!(
                matches!(runner.await.expect("join"), Err(EngineError::Canceled)),
                "{file}: {action:?}"
            );
            let saved = engine.get_task(id).await.expect("lookup").expect("row");
            assert_eq!(saved.state, expected, "{file}: {action:?}");
            if expected == Canceled {
                assert!(!part.try_exists().expect("check removal"));
            } else {
                assert_eq!(
                    std::fs::read(part).expect("partial"),
                    &payload[..4096],
                    "{file}: {action:?}"
                );
            }
        }
    }
    drop(lock_file);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn queued_download_cannot_replace_a_legacy_partial_changed_during_the_wait() {
    for restart in [false, true] {
        let tmp = tempdir().expect("tempdir");
        let base = std::fs::canonicalize(tmp.path()).expect("base");
        let backend = InMemBackend::new(8192);
        let loc = backend.doc_location(72);
        let engine = open_in_mem_engine_with(
            &base.join("state"),
            AppConfig {
                limit: 1,
                ..Default::default()
            },
            backend,
        )
        .await;
        let slot = engine
            .pool()
            .acquire_task_slot(Some(8192), &engine.cancel_token())
            .await
            .expect("hold slot");
        let part = base.join("queued.bin.part");
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
        let mut req = download_req(task.id, base.clone(), "queued.bin", 8192, loc);
        req.restart = restart;
        task.destination = Some(base.join("queued.bin"));
        task.staging_path = Some(part.clone());
        task.media = Some(req.media.clone());
        task.state = TransferState::Paused;
        task.bitmap.mark_range_done(0, 4096);
        let original = [6; 4096];
        std::fs::write(&part, original).expect("seed");
        engine
            .storage()
            .upsert_task_with_crc(
                &task,
                Some(tdl_storage::compute_part_header_crc32(&original)),
            )
            .await
            .expect("record");

        let waiter = tokio::spawn({
            let eng = engine.clone();
            async move { eng.run_download(req, eng.cancel_token()).await }
        });
        wait_until(
            || engine.pool().small_queue_in_flight() == 2,
            "download queued",
        )
        .await;
        let changed = [9; 4096];
        std::fs::write(&part, changed).expect("change during wait");
        drop(slot);
        let result = waiter.await.expect("waiter");
        assert_eq!(
            std::fs::read(&part).expect("replacement must survive"),
            changed
        );
        assert!(
            matches!(result, Err(EngineError::UnsafePath(_))),
            "{result:?}"
        );
        let saved = engine
            .get_task(task.id)
            .await
            .expect("lookup")
            .expect("old task");
        assert_eq!(saved.state, TransferState::Paused);
        assert_eq!(saved.bitmap.completed_bytes(), 4096);
        assert!(!base.join("queued.bin").exists());
        engine.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn canceled_slot_waiter_does_not_cancel_or_unlink_concurrently_claimed_task() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let engine = open_in_mem_engine(
        &data_dir,
        AppConfig {
            limit: 1,
            threads: 1,
            ..AppConfig::default()
        },
    )
    .await;
    let payload = MockTelegramCluster::deterministic_bytes(64 * 1024, 0xD4);
    let loc = FileLocation::Document {
        dc_id: 1,
        id: 9117,
        access_hash: 1,
        file_reference: vec![1, 2, 3],
        thumb_size: None,
    };

    let dl_dir = tmp.path().join("slot_race");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");

    // Deterministically occupy the sole global task slot (limit = 1).
    let slot_guard = engine
        .pool()
        .acquire_task_slot(Some(payload.len() as u64), &engine.cancel_token())
        .await
        .expect("hold sole global task slot");
    assert_eq!(engine.pool().small_queue_in_flight(), 1);

    // Seed an idle Paused task `target_id` with a `.part` file.
    let target_id = TransferId::new();
    let target_paths =
        crate::resolve_download_paths(&dl_dir, Path::new("target.bin"), target_id, true)
            .expect("target paths");
    std::fs::write(target_paths.part_path.as_path(), &payload[..4096]).expect("write part");
    let mut target_row = TransferTask::new(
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

    // Start `waiter` for `target_id` with `pause_on_cancel = false`; it passes precheck,
    // acquires its small-queue gate permit, and blocks on `global_task_sem` BEFORE claiming.
    let waiter_cancel = engine.cancel_token().child_token();
    let waiter_req = download_req(target_id, dl_dir, "target.bin", payload.len() as u64, loc);
    let waiter = tokio::spawn({
        let eng = engine.clone();
        let tok = waiter_cancel.clone();
        async move { eng.run_download(waiter_req, tok).await }
    });
    wait_until(
        || engine.pool().small_queue_in_flight() >= 2,
        "waiter reaching global task slot queue",
    )
    .await;

    // Simulate another process atomically claiming `target_id` into Running while `waiter` waits
    // for a slot, then cancel `waiter`.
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

    drop(slot_guard);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stream_switch_uses_the_stored_rate_limit_and_attempt_after_workers_stop() {
    let tmp = tempdir().expect("tempdir");
    let engine = open_in_mem_engine(tmp.path(), AppConfig::default()).await;
    for state in [TransferState::WaitingRateLimit, TransferState::Running] {
        let mut local = TransferTask::new(Namespace::default(), TransferKind::Download, 0, 100);
        local.state = TransferState::Running;
        // A worker completed a write but was stopped before publishing its
        // result to the shared state at the known-size to stream boundary.
        let mut stored = local.clone();
        stored.attempt = 7;
        stored.updated_at_ms = 200;
        stored.state = state;
        if state == TransferState::WaitingRateLimit {
            stored.rate_limit_until_ms = Some(500);
        }
        engine.storage().upsert_task(&stored).await.expect("seed");
        engine
            .inner
            .kernel
            .reconcile_rate_limit_and_flush(&mut local)
            .await
            .expect("stream boundary");
        let row = engine.get_task(local.id).await.expect("read").expect("row");
        assert_eq!(local.state, TransferState::Running);
        assert_eq!(local.state, row.state);
        assert_eq!(local.rate_limit_until_ms, None);
        assert_eq!(row.rate_limit_until_ms, None);
        assert_eq!(local.attempt, row.attempt);
        assert_eq!(
            local.attempt,
            7 + u32::from(state == TransferState::WaitingRateLimit)
        );
        assert_eq!(local.updated_at_ms, row.updated_at_ms);
    }
    engine.shutdown().await.expect("shutdown");
}
