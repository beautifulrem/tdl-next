use super::*;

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
