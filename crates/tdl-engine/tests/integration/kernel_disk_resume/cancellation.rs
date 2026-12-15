use super::*;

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
