use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tdl_core::{
    AppConfig, MediaDescriptor, Namespace, OriginRef, PeerIdKind, PeerRefData, TransferKind,
    TransferState, TransferTask,
};
use tdl_engine::{
    CancelToken, DownloadOptions, EngineConfig, EngineEvent, EngineHandle, KernelDownloadRequest,
};
use tdl_protocol::{BackendConfig, GrammersBackend, MtprotoBackend};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};
use tdl_tui::{
    TuiApp, TuiColorMode, TuiConfig, TuiTheme, TuiView, UiCommand, WorkerUpdate, render,
    spawn_worker, spawn_worker_with_backend,
};
use tempfile::tempdir;

async fn setup_test_engine_with_backend(
    cluster: Option<&MockTelegramCluster>,
) -> (
    tempfile::TempDir,
    Arc<EngineHandle>,
    Arc<GrammersBackend>,
    StorageHandle,
) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");

    let mut app = AppConfig::default();
    let backend_cfg = if let Some(_c) = cluster {
        BackendConfig {
            max_lanes_per_dc: app.pool_size,
            ..BackendConfig::default()
        }
    } else {
        // Bind then drop ephemeral TCP listener so port is guaranteed closed/offline.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let closed_addr = listener.local_addr().expect("addr");
        drop(listener);
        app.mtproto_endpoint = Some(closed_addr);
        BackendConfig {
            endpoint_override: Some((1, closed_addr)),
            ..BackendConfig::default()
        }
    };

    let session = match cluster {
        Some(c) => c.build_client_session(),
        None => {
            let s = tdl_protocol::TdlSession::new(1);
            s.set_dc_endpoint(
                1,
                app.mtproto_endpoint.expect("closed addr"),
                None,
                false,
                false,
            );
            Arc::new(s)
        }
    };

    let backend = Arc::new(
        GrammersBackend::connect(session, backend_cfg)
            .await
            .expect("connect backend"),
    );

    let mut cfg = EngineConfig::from_app_config(app).expect("engine config");
    cfg.disk.progress_emit_interval = Duration::ZERO;

    let engine = Arc::new(
        EngineHandle::open(
            cfg,
            storage.clone(),
            secrets,
            Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
            Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
        )
        .await
        .expect("open engine"),
    );
    (tmp, engine, backend, storage)
}

async fn setup_test_engine(
    cluster: Option<&MockTelegramCluster>,
) -> (tempfile::TempDir, Arc<EngineHandle>, StorageHandle) {
    let (tmp, engine, _backend, storage) = setup_test_engine_with_backend(cluster).await;
    (tmp, engine, storage)
}

/// Seeds a channel with one media file, spawns a worker, loads dialogs + media,
/// and starts the download. Returns the pieces tests need to drive or observe it.
async fn setup_stalled_download_worker(
    cluster: &MockTelegramCluster,
    file_id: i64,
    payload: &[u8],
    file_name: &str,
    chunk_delay: Option<Duration>,
) -> (
    tempfile::TempDir,
    Arc<EngineHandle>,
    StorageHandle,
    tdl_tui::WorkerHandle,
    TuiApp,
    CancelToken,
) {
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 555,
            title: "Test Channel 测试频道".to_string(),
            username: Some("testchannel".to_string()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster.seed_file(file_id, payload.to_vec()).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 1,
            peer_id: 2001,
            grouped_id: None,
            text: "sample".to_string(),
            file_id,
            file_name: file_name.to_string(),
            dc_id: 1,
        })
        .await;
    if let Some(d) = chunk_delay {
        cluster.faults.update(|f| f.chunk_delay = Some(d)).await;
    }

    let (tmp, engine, storage) = setup_test_engine(Some(cluster)).await;
    let cfg = TuiConfig {
        download_dir: tmp.path().join("downloads"),
        ..TuiConfig::default()
    };
    let cancel = CancelToken::new();
    let mut worker = spawn_worker(
        Arc::clone(&engine),
        storage.clone(),
        cfg.clone(),
        cancel.clone(),
    );
    let mut app = TuiApp::new(cfg, TuiTheme::from_mode(TuiColorMode::Color));

    async fn pump(app: &mut TuiApp, worker: &mut tdl_tui::WorkerHandle, ms: u64) {
        while let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(ms), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
    }

    worker
        .cmd_tx
        .send(UiCommand::LoadDialogs)
        .await
        .expect("send");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while app.chats.dialogs.is_empty() && tokio::time::Instant::now() < deadline {
        pump(&mut app, &mut worker, 200).await;
    }
    assert_eq!(app.chats.dialogs.len(), 1);

    let peer = PeerRefData {
        id: 2001,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };
    worker
        .cmd_tx
        .send(UiCommand::LoadChatMedia {
            before: 0,
            peer,
            is_forum: false,
        })
        .await
        .expect("send load media");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !app.chats.dialogs[0].loaded && tokio::time::Instant::now() < deadline {
        pump(&mut app, &mut worker, 200).await;
    }
    assert_eq!(app.chats.dialogs[0].messages.len(), 1);
    app.set_view(TuiView::Chats);
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    let cmd = app
        .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE))
        .expect("download selected media");
    assert!(matches!(cmd, UiCommand::StartMediaDownload { .. }));
    worker.cmd_tx.send(cmd).await.expect("send start dl");
    (tmp, engine, storage, worker, app, cancel)
}

#[tokio::test]
async fn worker_chats_lazy_load_download_and_pause_resume_lifecycle() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(64 * 1024, 0xAB);
    let (tmp, engine, storage, mut worker, mut app, cancel) =
        setup_stalled_download_worker(&cluster, 9001, &payload, "中文媒體_テスト.bin", None).await;
    let dl_dir = tmp.path().join("downloads");
    let peer = PeerRefData {
        id: 2001,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };

    let expected_path = dl_dir.join("中文媒體_テスト.bin");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !expected_path.exists() && tokio::time::Instant::now() < deadline {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
    }
    assert!(expected_path.exists(), "downloaded CJK file missing");
    assert_eq!(std::fs::read(&expected_path).expect("read"), payload);

    let loc = match &app.chats.dialogs[0].messages[0].media {
        Some(m) => m.location.clone(),
        None => panic!("media missing"),
    };

    // Test ResumeTask re-dispatch from a persisted Paused download task.
    let mut paused_task = TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        payload.len() as u64,
        1_700_000_010,
    );
    paused_task.state = TransferState::Paused;
    let resume_dest = dl_dir.join("resumed_file.bin");
    paused_task.destination = Some(resume_dest.clone());
    paused_task.media = Some(MediaDescriptor {
        file_name: Some("resumed_file.bin".to_string()),
        mime_type: Some("application/octet-stream".to_string()),
        size: Some(payload.len() as u64),
        location: loc,
        origin: OriginRef::Message {
            peer,
            message_id: 1,
        },
    });
    storage
        .upsert_task(&paused_task)
        .await
        .expect("upsert paused");

    worker
        .cmd_tx
        .send(UiCommand::ResumeTask(paused_task.id))
        .await
        .expect("send resume");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !resume_dest.exists() && tokio::time::Instant::now() < deadline {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
    }
    assert!(resume_dest.exists(), "resumed download did not complete");

    // Verify rendering works cleanly with live worker state.
    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).expect("term");
    terminal.draw(|f| render(f, &mut app)).expect("draw");

    // Verify run_download + pause/cancel still works cleanly.
    let dl_req = KernelDownloadRequest {
        task_id: None,
        namespace: Namespace::default(),
        media: paused_task.media.expect("media"),
        base_dir: dl_dir,
        relative_path: PathBuf::from("extra.bin"),
        create_base_dir: true,
        overwrite: true,
        restart: false,
        pause_on_cancel: true,
        takeout: None,
    };
    let res = engine.run_download(dl_req, cancel.child_token()).await;
    assert!(res.is_ok());

    cancel.cancel();
    let _ = worker.join_handle.await;
}

/// Waits until the started download is `Running`, applying worker updates meanwhile.
async fn wait_for_running_task(
    storage: &StorageHandle,
    worker: &mut tdl_tui::WorkerHandle,
    app: &mut TuiApp,
) -> tdl_core::TransferId {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let tasks = storage.list_tasks(None, None).await.expect("list tasks");
        if let Some(t) = tasks.iter().find(|t| t.state == TransferState::Running) {
            return t.id;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "download never reached Running state: {tasks:?}"
        );
        while let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(30), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_state(
    storage: &StorageHandle,
    worker: &mut tdl_tui::WorkerHandle,
    app: &mut TuiApp,
    id: tdl_core::TransferId,
    want: TransferState,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        while let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
        let task = storage.get_task(id).await.expect("get").expect("row");
        if task.state == want {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "task stuck in {:?}, wanted {want:?}",
            task.state
        );
    }
}

async fn wait_for_part_file(
    part: &std::path::Path,
    worker: &mut tdl_tui::WorkerHandle,
    app: &mut TuiApp,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        if part.exists() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "running download never created .part file {}",
            part.display()
        );
        while let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(30), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// A cancellation commits its terminal row before the runner checks path
// ownership and removes the staging file. A quiet UI is not a cleanup fence.
async fn wait_for_part_removal(part: &std::path::Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !matches!(part.try_exists(), Ok(false)) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "canceled download left {}",
            part.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn canceling_a_running_download_discards_its_part_file() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(4 * 1024 * 1024, 0xCF);
    let (_tmp, _engine, storage, mut worker, mut app, cancel) = setup_stalled_download_worker(
        &cluster,
        9004,
        &payload,
        "doomed.bin",
        Some(Duration::from_millis(300)),
    )
    .await;
    let task_id = wait_for_running_task(&storage, &mut worker, &mut app).await;
    let part = storage
        .get_task(task_id)
        .await
        .expect("get task")
        .expect("row")
        .staging_path
        .expect("staging path");
    wait_for_part_file(&part, &mut worker, &mut app).await;

    worker
        .cmd_tx
        .send(UiCommand::CancelTask(task_id))
        .await
        .expect("send cancel");
    wait_for_state(
        &storage,
        &mut worker,
        &mut app,
        task_id,
        TransferState::Canceled,
    )
    .await;
    wait_for_part_removal(&part).await;

    cancel.cancel();
    let _ = worker.join_handle.await;
}

#[tokio::test]
async fn pausing_a_running_download_reports_paused_not_failed() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(4 * 1024 * 1024, 0xCE);
    let (_tmp, _engine, storage, mut worker, mut app, cancel) = setup_stalled_download_worker(
        &cluster,
        9003,
        &payload,
        "slow.bin",
        Some(Duration::from_millis(300)),
    )
    .await;
    let task_id = wait_for_running_task(&storage, &mut worker, &mut app).await;
    let part = storage
        .get_task(task_id)
        .await
        .expect("get task")
        .expect("row")
        .staging_path
        .expect("staging path");
    wait_for_part_file(&part, &mut worker, &mut app).await;

    worker
        .cmd_tx
        .send(UiCommand::PauseTask(task_id))
        .await
        .expect("send pause");
    wait_for_state(
        &storage,
        &mut worker,
        &mut app,
        task_id,
        TransferState::Paused,
    )
    .await;
    // Let the stopped download report back before checking the final banner.
    while let Ok(Some(upd)) =
        tokio::time::timeout(Duration::from_millis(500), worker.update_rx.recv()).await
    {
        app.apply_worker_update(upd);
    }
    let banner = app.status.as_ref().expect("status banner");
    assert!(
        !banner.is_error && banner.message == "Paused 'slow.bin'",
        "pause must not be reported as a failure: {banner:?}"
    );
    assert!(part.exists(), "pause must keep the .part for resume");

    // Canceling the paused task discards its staging file.
    worker
        .cmd_tx
        .send(UiCommand::CancelTask(task_id))
        .await
        .expect("send cancel");
    wait_for_state(
        &storage,
        &mut worker,
        &mut app,
        task_id,
        TransferState::Canceled,
    )
    .await;
    wait_for_part_removal(&part).await;

    cancel.cancel();
    let _ = worker.join_handle.await;
}

#[tokio::test]
async fn worker_exit_during_stalled_download_persists_paused_not_running() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(4 * 1024 * 1024, 0xCD);
    let (_tmp, _engine, storage, mut worker, mut app, cancel) = setup_stalled_download_worker(
        &cluster,
        9002,
        &payload,
        "big.bin",
        Some(Duration::from_millis(300)),
    )
    .await;

    let task_id = wait_for_running_task(&storage, &mut worker, &mut app).await;

    cancel.cancel();
    let join = &mut worker.join_handle;
    let _ = tokio::time::timeout(Duration::from_secs(10), &mut *join)
        .await
        .expect("worker must exit within bounded time");

    let task = storage
        .get_task(task_id)
        .await
        .expect("get task")
        .expect("task row");
    assert_eq!(
        task.state,
        TransferState::Paused,
        "cancelled download must persist Paused, not {:?}",
        task.state
    );
}

#[tokio::test]
async fn chat_queries_wait_for_the_same_home_dc_as_transfers() {
    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend, storage) = setup_test_engine_with_backend(Some(&cluster)).await;
    cluster
        .faults
        .update(|f| {
            f.constructor_flood_waits
                .insert(0x61e3_f854, vec![(60, false)]);
        })
        .await;
    engine.pool().refresh_hints().await;
    assert!(
        engine
            .pool_metrics()
            .await
            .active_cooldowns
            .iter()
            .any(|dc| dc.dc_id == Some(1))
    );
    cluster.clear_audit_log().await;
    let cancel = CancelToken::new();
    let mut worker = spawn_worker(
        engine.clone(),
        storage,
        TuiConfig::default(),
        cancel.clone(),
    );
    let peer = tdl_protocol::PeerRefData {
        id: 2001,
        kind: tdl_protocol::PeerIdKind::Channel,
        access_hash: Some(555),
    };
    for cmd in [
        UiCommand::LoadDialogs,
        UiCommand::LoadChatMedia {
            before: 0,
            peer: peer.clone(),
            is_forum: false,
        },
        UiCommand::LoadChatMedia {
            before: 0,
            peer,
            is_forum: true,
        },
    ] {
        worker.cmd_tx.send(cmd).await.expect("chat request");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match worker.update_rx.recv().await.expect("worker update") {
                    WorkerUpdate::EngineEvent(ev)
                        if matches!(*ev, EngineEvent::RateLimitWait { dc_id: Some(1), .. }) =>
                    {
                        break;
                    }
                    WorkerUpdate::DialogsLoaded { .. } | WorkerUpdate::ChatMediaLoaded { .. } => {
                        panic!("chat query completed before the cooldown expired")
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("chat query observed the cooldown");
    }
    assert!(cluster.audit_log().await.is_empty());
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), worker.join_handle)
        .await
        .expect("quit during a cooldown")
        .expect("worker");
    assert!(cluster.audit_log().await.is_empty());
    backend.shutdown().await;
}

#[tokio::test]
async fn offline_closed_endpoint_degrades_gracefully_across_all_views() {
    let (_tmp, engine, storage) = setup_test_engine(None).await;
    let cfg = TuiConfig::default();
    let cancel = CancelToken::new();
    let mut worker = spawn_worker(Arc::clone(&engine), storage, cfg.clone(), cancel.clone());
    let mut app = TuiApp::new(cfg, TuiTheme::from_mode(TuiColorMode::Mono));

    worker
        .cmd_tx
        .send(UiCommand::LoadDialogs)
        .await
        .expect("send");
    worker
        .cmd_tx
        .send(UiCommand::RefreshNetworkDiagnostics)
        .await
        .expect("send");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while app.chats.dialogs_error.is_none() && tokio::time::Instant::now() < deadline {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
    }

    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("term");
    for view in TuiView::ALL {
        app.set_view(view);
        terminal
            .draw(|f| render(f, &mut app))
            .expect("draw offline");
    }

    // Simulate RecvError::Lagged recovery.
    let snap = engine.snapshot().await;
    app.apply_worker_update(WorkerUpdate::ProgressResync {
        namespace: Namespace::default(),
        snapshot: Box::new(snap),
    });
    app.apply_engine_event(EngineEvent::Error {
        task_id: None,
        message: "simulated offline error".to_string(),
        retryable: true,
    });
    assert!(app.status.as_ref().is_some_and(|s| s.is_error));

    cancel.cancel();
    let _ = worker.join_handle.await;
}

#[tokio::test]
async fn task_refreshes_finish_publishing_before_the_next_read() {
    let (_tmp, engine, storage) = setup_test_engine(None).await;
    let cancel = CancelToken::new();
    let mut worker = spawn_worker(engine, storage, TuiConfig::default(), cancel.clone());
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(
            worker.update_rx.recv().await.expect("startup"),
            WorkerUpdate::AccountsLoaded { .. }
        ) {}
        // Manual refreshes run alongside the coalesced progress poll.
        for _ in 0..8 {
            worker
                .cmd_tx
                .send(UiCommand::RefreshAll)
                .await
                .expect("manual");
            worker
                .cmd_tx
                .send(UiCommand::RefreshTasks)
                .await
                .expect("timer");
        }
        let mut pending_history = false;
        let mut completed = 0;
        while completed < 9 {
            match worker.update_rx.recv().await.expect("update") {
                WorkerUpdate::TasksLoaded { .. } => {
                    assert!(!pending_history, "overlapping task snapshots");
                    pending_history = true;
                }
                WorkerUpdate::HistoryLoaded { .. } => {
                    assert!(pending_history);
                    pending_history = false;
                    completed += 1;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("manual refreshes and at least one timer poll");
    cancel.cancel();
    let _ = worker.join_handle.await;
}

#[tokio::test]
async fn network_refreshes_include_external_transfer_progress() {
    let (_tmp, engine, storage) = setup_test_engine(None).await;
    let cancel = CancelToken::new();
    let mut worker = spawn_worker(engine, storage, TuiConfig::default(), cancel.clone());
    tokio::time::timeout(Duration::from_secs(5), async {
        // Accounts are sent after the initial snapshot and task list.
        while !matches!(
            worker.update_rx.recv().await.expect("startup"),
            WorkerUpdate::AccountsLoaded { .. }
        ) {}
        for command in [
            UiCommand::RefreshNetworkMetrics,
            UiCommand::RefreshNetworkDiagnostics,
        ] {
            worker.cmd_tx.send(command).await.expect("refresh network");
            loop {
                match worker.update_rx.recv().await.expect("refresh update") {
                    WorkerUpdate::TasksLoaded { .. } => break,
                    WorkerUpdate::AccountsLoaded { .. } => panic!("unexpected account refresh"),
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("network polls and manual refresh must load persisted task progress");
    cancel.cancel();
    let _ = worker.join_handle.await;
}

#[tokio::test]
async fn refresh_tasks_updates_tasks_without_reloading_accounts() {
    let (_tmp, engine, storage) = setup_test_engine(None).await;
    let cancel = CancelToken::new();
    let cfg = TuiConfig::default();
    let mut worker = spawn_worker(Arc::clone(&engine), storage, cfg, cancel.clone());

    let mut saw_initial_accounts = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_initial_accounts && tokio::time::Instant::now() < deadline {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
            && matches!(upd, WorkerUpdate::AccountsLoaded { .. })
        {
            saw_initial_accounts = true;
        }
    }
    assert!(saw_initial_accounts, "expected startup AccountsLoaded");
    while tokio::time::timeout(Duration::from_millis(50), worker.update_rx.recv())
        .await
        .is_ok_and(|o| o.is_some())
    {}

    for _ in 0..6 {
        worker
            .cmd_tx
            .send(UiCommand::RefreshTasks)
            .await
            .expect("send RefreshTasks");
    }

    let mut saw_snapshot = false;
    let mut saw_tasks = false;
    let mut saw_history = false;
    let mut extra_accounts = 0usize;
    let collect_until = tokio::time::Instant::now() + Duration::from_millis(250);
    while tokio::time::Instant::now() < collect_until {
        match tokio::time::timeout(Duration::from_millis(50), worker.update_rx.recv()).await {
            Ok(Some(WorkerUpdate::EngineSnapshot(_))) => saw_snapshot = true,
            Ok(Some(WorkerUpdate::TasksLoaded { .. })) => saw_tasks = true,
            Ok(Some(WorkerUpdate::HistoryLoaded { .. })) => saw_history = true,
            Ok(Some(WorkerUpdate::AccountsLoaded { .. })) => extra_accounts += 1,
            Ok(Some(_)) => {}
            Err(_) | Ok(None) => {
                if saw_snapshot && saw_tasks && saw_history {
                    break;
                }
            }
        }
    }

    assert!(saw_snapshot && saw_tasks && saw_history);
    assert_eq!(
        extra_accounts, 0,
        "periodic RefreshTasks must skip SecretStore refresh_accounts()"
    );

    cancel.cancel();
    let _ = worker.join_handle.await;
}

#[tokio::test]
async fn worker_exit_flushes_storage_without_managed_backend() {
    let (tmp, engine, _default_storage) = setup_test_engine(None).await;
    let mut opts = StorageOptions::in_data_dir(&tmp.path().join("slow_flush"));
    opts.bitmap_flush_interval = Duration::from_secs(60);
    opts.bitmap_flush_batch_size = 1000;
    let slow_storage = StorageHandle::open(opts).await.expect("open slow storage");

    let mut task = TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        1_048_576,
        1_700_000_000,
    );
    task.state = TransferState::Paused;
    slow_storage.upsert_task(&task).await.expect("seed task");

    let cancel = CancelToken::new();
    let worker = spawn_worker(
        Arc::clone(&engine),
        slow_storage.clone(),
        TuiConfig::default(),
        cancel.clone(),
    );

    slow_storage
        .mark_chunk_done(task.id, 1_048_576, 0, 262_144, None, 1_700_000_010)
        .await
        .expect("mark chunk");
    assert_eq!(slow_storage.metrics().pending_overlay_bitmaps, 1);

    cancel.cancel();
    worker.join_handle.await.expect("worker join");
    assert_eq!(
        slow_storage.metrics().pending_overlay_bitmaps,
        0,
        "worker shutdown must flush pending storage writes even when managed_backend is None"
    );
    slow_storage
        .shutdown()
        .await
        .expect("shutdown slow storage");
}

mod accounts;
mod resume;
