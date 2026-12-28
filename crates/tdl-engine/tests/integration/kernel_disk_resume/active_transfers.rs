use super::*;

#[tokio::test]
async fn pause_does_not_undo_permanent_cancel_on_active_upload() {
    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend) = setup_engine(&cluster, crate::common::single_worker()).await;
    let src = tmp.path().join("cancel_up.bin");
    let data = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x71);
    std::fs::write(&src, &data).expect("write");

    let up_id = TransferId::new();
    let res = {
        let upload = engine.run_upload(
            upload_request(Some(up_id), src, "cancel_up.bin"),
            engine.cancel_token(),
        );
        tokio::pin!(upload);
        events::wait_for_running(&engine, up_id, &mut upload).await;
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
    let (tmp, engine, backend) = setup_engine(&cluster, crate::common::single_worker()).await;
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
    let progress = events::first_progress(engine.subscribe(), active_id);
    let eng = engine.clone();
    let active = tokio::spawn({
        let req = req.clone();
        async move { eng.run_download(req, eng.cancel_token()).await }
    });
    progress.await;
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
        .run_download(req, engine.cancel_token())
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
    interrupted_claim(false, StopWrite::Normal).await;
}

#[tokio::test]
async fn interrupted_restart_receipt_replaces_the_cached_terminal_attempt() {
    interrupted_claim(true, StopWrite::Normal).await;
}

#[tokio::test]
async fn failed_stop_of_an_unacknowledged_claim_never_publishes_a_phantom_runner() {
    interrupted_claim(true, StopWrite::Blocked).await;
}

#[tokio::test]
async fn interrupted_claim_retries_a_transient_stop_before_unlocking() {
    interrupted_claim(true, StopWrite::Transient).await;
}

enum StopWrite {
    Normal,
    Transient,
    Blocked,
}

async fn interrupted_claim(restart: bool, stop: StopWrite) {
    let cluster = MockTelegramCluster::start().await;
    let loc = cluster.seed_file(5202, vec![42; 4096]).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let id = TransferId::new();
    let mut req = download_request_for_file(
        Some(id),
        tmp.path().to_owned(),
        "claim.bin",
        4096,
        loc,
        true,
        true,
    );
    if restart {
        engine
            .run_download(req.clone(), engine.cancel_token())
            .await
            .expect("complete predecessor");
        assert_eq!(
            engine.snapshot().await.tasks[0].state,
            TransferState::Completed
        );
        req.restart = true;
    }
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
                if restart && task.state == TransferState::Completed {
                    continue;
                }
                assert_eq!(task.state, TransferState::Running);
                break;
            }
        }
    })
    .await
    .expect("claim commit");
    if !matches!(stop, StopWrite::Normal) {
        barrier
            .execute_batch(
                "CREATE TRIGGER reject_stop BEFORE UPDATE OF state ON tasks
               BEGIN SELECT RAISE(ABORT, 'stop unavailable'); END;",
            )
            .expect("reject stop writes");
    }
    drop(barrier);
    while let Ok(ev) = events.try_recv() {
        assert!(!matches!(ev, EngineEvent::TaskAdded { task_id, .. } if task_id == id));
    }
    drop(running);
    if matches!(stop, StopWrite::Transient) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match events.recv().await.expect("retry event") {
                    EngineEvent::LogNotice { message, .. } if message.contains("Retrying once") => {
                        break;
                    }
                    EngineEvent::Error { message, .. } => {
                        panic!("gave up after first failure: {message}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("retry notice");
        rusqlite::Connection::open(engine.storage().db_path())
            .expect("unblock storage")
            .execute_batch("DROP TRIGGER reject_stop;")
            .expect("allow stop");
    }
    if matches!(stop, StopWrite::Blocked) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match events.recv().await.expect("cleanup event") {
                    EngineEvent::Error {
                        task_id: Some(t),
                        message,
                        ..
                    } if t == id => {
                        assert!(message.contains("stop unavailable"), "{message}");
                        break;
                    }
                    EngineEvent::TaskAdded { task_id, .. }
                    | EngineEvent::TaskStateChanged {
                        task_id,
                        to: TransferState::Running,
                        ..
                    } => {
                        assert_ne!(task_id, id, "no worker owns an unacknowledged claim");
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("cleanup failure");
        assert_eq!(
            engine.snapshot().await.tasks[0].state,
            TransferState::Completed
        );
        engine.shutdown().await.expect("shutdown");
        backend.shutdown().await;
        return;
    }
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
    if restart {
        let snapshot = engine.snapshot().await;
        let latest = snapshot
            .tasks
            .iter()
            .find(|s| s.task_id == id)
            .expect("cached task");
        assert_eq!(latest.state, TransferState::Canceled);
        assert_eq!(latest.bytes_done, 0);
        let mut transitions = Vec::new();
        while let Ok(ev) = events.try_recv() {
            if let EngineEvent::TaskStateChanged { task_id, to, .. } = ev
                && task_id == id
            {
                transitions.push(to);
            }
        }
        assert!(
            !transitions.contains(&TransferState::Running),
            "a dropped claim never ran"
        );
        assert_eq!(transitions.last(), Some(&TransferState::Canceled));
    }
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn dropping_a_running_download_lets_cancel_task_reach_its_row() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x4D);
    let size = payload.len() as u64;
    let loc = cluster.seed_file(5201, payload).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;
    let (tmp, engine, backend) = setup_engine(&cluster, crate::common::single_worker()).await;
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    let id = TransferId::new();
    let req = download_request_for_file(Some(id), out_dir, "dropped.bin", size, loc, true, true);
    let progress = events::first_progress(engine.subscribe(), id);
    let eng = engine.clone();
    let running = tokio::spawn(async move { eng.run_download(req, eng.cancel_token()).await });
    progress.await;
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
    let mut original =
        Box::pin(engine.run_download(request("original.bin"), engine.cancel_token()));
    events::wait_for_running(&engine, id, &mut original).await;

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
                        restart,
                        ..upload_request(Some(task.id), src.clone(), "source.bin")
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

#[tokio::test]
async fn allowed_dirs_limit_where_a_kernel_download_lands() {
    let cluster = MockTelegramCluster::start().await;
    let loc = cluster.seed_file(5107, vec![7; 4096]).await;
    let tmp = tempdir().expect("tempdir");
    let app = AppConfig {
        allowed_dirs: Some(vec![tmp.path().join("in")]),
        ..AppConfig::default()
    };
    let (engine, _backend) = open_engine_in_dir(&cluster, &tmp.path().join("state"), app).await;
    let request = |dir: &str| {
        let dir = tmp.path().join(dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        download_request_for_file(None, dir, "file.bin", 4096, loc.clone(), true, true)
    };
    // A clone forward keeps its files in one folder of the data directory.
    for (dir, allowed) in [
        ("out", false),
        ("in/sub", true),
        ("state/staging", true),
        ("state/other", false),
    ] {
        let result = engine
            .run_download(request(dir), engine.cancel_token())
            .await;
        let refused = matches!(&result, Err(EngineError::Policy(_)));
        assert_eq!((refused, result.is_ok()), (!allowed, allowed), "{dir}");
    }
    #[cfg(unix)]
    {
        let staging = tmp.path().join("state/staging");
        std::fs::remove_dir_all(&staging).expect("remove staging");
        std::os::unix::fs::symlink(tmp.path().join("out"), &staging).expect("link staging");
        let err = engine
            .run_download(request("state/staging"), engine.cancel_token())
            .await
            .expect_err("a link does not open its target");
        assert!(matches!(err, EngineError::Policy(_)), "{err:?}");
    }
    let resumed = tdl_engine::KernelDownloadRequest {
        task_id: Some(TransferId::new()),
        ..request("out")
    };
    let err = engine
        .resume_download(resumed, engine.cancel_token())
        .await
        .expect_err("a download outside the folders is not resumed");
    assert!(matches!(err, EngineError::Policy(_)), "{err:?}");
    assert!(!tmp.path().join("out/file.bin").exists());
}
