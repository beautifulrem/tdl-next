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
async fn logout_confirmation_cannot_revoke_a_replaced_inactive_session() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend, storage) = setup_test_engine_with_backend(Some(&cluster)).await;
    let ns = Namespace::new("work").expect("namespace");
    let profile = tdl_core::AppProfile::builtin();
    storage
        .save_session_split_with_proxy(
            engine.secrets(),
            &ns,
            &profile,
            (Some(9001), None),
            &cluster.build_client_session().export_snapshot(),
            100,
        )
        .await
        .expect("original account");
    let cfg = TuiConfig {
        initial_view: TuiView::Accounts,
        ..Default::default()
    };
    let cancel = CancelToken::new();
    let mut worker = spawn_worker_with_backend(
        Arc::clone(&engine),
        Some(backend),
        None,
        storage.clone(),
        cfg.clone(),
        cancel.clone(),
    );
    let mut app = TuiApp::new(cfg, TuiTheme::from_mode(TuiColorMode::Mono));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !app.accounts.entries.iter().any(|a| a.user_id == Some(9001)) {
            app.apply_worker_update(worker.update_rx.recv().await.expect("accounts"));
        }
    })
    .await
    .expect("load accounts");
    app.accounts.selected = app
        .accounts
        .entries
        .iter()
        .position(|a| a.namespace == ns)
        .expect("work");
    let key = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);
    assert!(app.handle_key(key('L')).is_none());
    assert!(
        matches!(&app.auth.modal, Some(tdl_tui::AuthModal::ConfirmLogout {namespace, ..}) if namespace == &ns)
    );

    let other = StorageHandle::open_in_dir(&tmp.path().join("state"))
        .await
        .expect("second process");
    other
        .save_session_split_with_proxy(
            engine.secrets(),
            &ns,
            &profile,
            (Some(9002), None),
            &cluster.build_client_session().export_snapshot(),
            101,
        )
        .await
        .expect("replace inactive account");
    let revision = other
        .session_revision(&ns)
        .await
        .expect("replacement revision");
    cluster.clear_audit_log().await;
    worker
        .cmd_tx
        .send(app.handle_key(key('y')).expect("confirmation"))
        .await
        .expect("logout");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match worker.update_rx.recv().await.expect("logout result") {
                WorkerUpdate::LoggedOut(_) => panic!("logged out the replacement"),
                WorkerUpdate::StatusBanner {
                    is_error: true,
                    message,
                    ..
                } => {
                    assert!(message.contains("changed"), "{message}");
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("reject stale confirmation");
    assert_eq!(
        other.session_revision(&ns).await.expect("revision"),
        revision
    );
    assert_eq!(
        engine
            .secrets()
            .load_account(&ns)
            .expect("credentials")
            .user_id,
        Some(9002)
    );
    assert!(
        cluster
            .audit_log()
            .await
            .iter()
            .all(|e| e.rpc_name != "auth.logOut")
    );
    // A fresh confirmation of the newly displayed session still works.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !app.accounts.entries.iter().any(|a| a.user_id == Some(9002)) {
            app.apply_worker_update(worker.update_rx.recv().await.expect("refresh accounts"));
        }
        app.accounts.selected = app
            .accounts
            .entries
            .iter()
            .position(|a| a.namespace == ns)
            .expect("work");
        assert!(app.handle_key(key('L')).is_none());
        worker
            .cmd_tx
            .send(app.handle_key(key('y')).expect("confirm again"))
            .await
            .expect("logout");
        loop {
            if let WorkerUpdate::LoggedOut(summary) = worker.update_rx.recv().await.expect("result")
            {
                assert_eq!(summary.namespace, ns);
                assert!(summary.remote_logged_out && summary.local_purged);
                break;
            }
        }
    })
    .await
    .expect("logout after refresh");
    assert!(engine.secrets().load_account(&ns).is_err());
    cancel.cancel();
    worker.join_handle.await.expect("worker exit");
    other.shutdown().await.expect("second process exit");
}

#[tokio::test]
async fn external_session_replacement_requires_reopening_before_more_chat_queries() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let first = MockTelegramCluster::start().await;
    first.seed_default_e2e().await;
    let second = MockTelegramCluster::start().await;
    second
        .seed_channel(MockChannelSpec {
            id: 3100,
            access_hash: 3101,
            title: "Replacement".into(),
            username: None,
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("state");
    let storage = StorageHandle::open_in_dir(&dir).await.expect("storage");
    let secrets = SecretStore::open(&dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let ns = Namespace::default();
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &tdl_core::AppProfile::builtin(),
            (Some(1001), None),
            &first.build_client_session().export_snapshot(),
            100,
        )
        .await
        .expect("initial account");
    let cancel = CancelToken::new();
    let config = EngineConfig::from_app_config(AppConfig {
        data_dir: dir.clone(),
        ..Default::default()
    })
    .expect("config");
    let (engine, backend) = EngineHandle::open_for_namespace(
        config,
        storage.clone(),
        secrets.clone(),
        Default::default(),
        &cancel,
    )
    .await
    .expect("open account");
    let cfg = TuiConfig {
        initial_view: TuiView::Chats,
        ..Default::default()
    };
    let mut worker = spawn_worker_with_backend(
        Arc::new(engine),
        Some(backend),
        None,
        storage,
        cfg.clone(),
        cancel.clone(),
    );
    let mut app = TuiApp::new(cfg, TuiTheme::from_mode(TuiColorMode::Mono));
    tokio::time::timeout(Duration::from_secs(5), async {
        while app.chats.dialogs.is_empty() {
            app.apply_worker_update(worker.update_rx.recv().await.expect("initial dialogs"));
        }
    })
    .await
    .expect("load original dialogs");
    let old = app.chats.dialogs[0].dialog.clone();
    let replacement = StorageHandle::open_in_dir(&dir)
        .await
        .expect("second process");
    replacement
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &tdl_core::AppProfile::builtin(),
            (Some(9002), None),
            &second.build_client_session().export_snapshot(),
            101,
        )
        .await
        .expect("replace account");
    first.clear_audit_log().await;
    worker
        .cmd_tx
        .send(UiCommand::LoadChatMedia {
            before: 0,
            peer: old.peer.clone(),
            is_forum: false,
        })
        .await
        .expect("request stale history");
    let update = tokio::time::timeout(Duration::from_secs(5), worker.update_rx.recv())
        .await
        .expect("detect replacement")
        .expect("worker response");
    app.apply_worker_update(update);
    assert!(app.chats.dialogs.is_empty(), "stale chat still visible");
    assert!(
        first.audit_log().await.is_empty(),
        "queried the old account"
    );
    app.apply_worker_update(WorkerUpdate::DialogsLoaded {
        namespace: ns.clone(),
        dialogs: vec![old],
        error: None,
    });
    assert!(
        app.chats.dialogs.is_empty(),
        "late reply restored stale dialogs"
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 20)).expect("terminal");
    terminal
        .draw(|f| render(f, &mut app))
        .expect("reopen prompt");
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        screen.contains("Session changed") && screen.contains("Enter"),
        "{screen}"
    );
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE))
            .is_none()
    );
    let reopen = app
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .expect("reopen");
    worker.cmd_tx.send(reopen).await.expect("reopen command");
    tokio::time::timeout(Duration::from_secs(5), async {
        while app.chats.dialogs.is_empty() {
            app.apply_worker_update(worker.update_rx.recv().await.expect("replacement dialogs"));
        }
    })
    .await
    .expect("reload replacement");
    assert_eq!(app.chats.dialogs[0].dialog.title, "Replacement");
    // Periodic task refreshes must detect a replacement even when the user
    // never opens Chats again and the same owner signs in.
    replacement
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &tdl_core::AppProfile::builtin(),
            (Some(9002), None),
            &second.build_client_session().export_snapshot(),
            102,
        )
        .await
        .expect("refresh session");
    worker
        .cmd_tx
        .send(UiCommand::RefreshTasks)
        .await
        .expect("refresh");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !app.chats.dialogs.is_empty() {
            app.apply_worker_update(worker.update_rx.recv().await.expect("detect stale session"));
        }
    })
    .await
    .expect("periodic refresh must clear the old account");
    assert!(app.accounts.entries.is_empty());
    cancel.cancel();
    worker.join_handle.await.expect("worker exit");
    replacement.shutdown().await.expect("second process exit");
}

#[tokio::test]
async fn switch_namespace_clears_stale_dialogs_and_rebinds_worker_engine() {
    let cluster_a = MockTelegramCluster::start().await;
    cluster_a
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 111,
            title: "Default Private Chat".to_string(),
            username: Some("defaultchat".to_string()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let cluster_b = MockTelegramCluster::start().await;
    cluster_b
        .seed_channel(MockChannelSpec {
            id: 3002,
            access_hash: 222,
            title: "Work Secret Channel".to_string(),
            username: Some("workchat".to_string()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let (tmp, engine, initial_backend, storage) =
        setup_test_engine_with_backend(Some(&cluster_a)).await;
    let ns_work = Namespace::new("work").expect("work ns");

    // Persist authenticated session for `work` pointing at `cluster_b` in the shared store.
    storage
        .save_session_split_with_proxy(
            engine.secrets(),
            &ns_work,
            &tdl_core::AppProfile::builtin(),
            (Some(9002), None),
            &cluster_b.build_client_session().export_snapshot(),
            1_700_000_000,
        )
        .await
        .expect("persist work session");

    let cfg = TuiConfig {
        download_dir: tmp.path().join("downloads"),
        ..TuiConfig::default()
    };
    let cancel = CancelToken::new();
    let mut worker = spawn_worker_with_backend(
        Arc::clone(&engine),
        Some(initial_backend),
        Some("127.0.0.1:1".to_string()),
        storage.clone(),
        cfg.clone(),
        cancel.clone(),
    );
    let mut app = TuiApp::new(cfg, TuiTheme::from_mode(TuiColorMode::Color));

    // 1. Load dialogs on initial `default` namespace -> sees `cluster_a`'s chat.
    worker
        .cmd_tx
        .send(UiCommand::LoadDialogs)
        .await
        .expect("send load dialogs");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while app.chats.dialogs.is_empty() && tokio::time::Instant::now() < deadline {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
    }
    assert_eq!(app.chats.dialogs.len(), 1);
    assert_eq!(app.chats.dialogs[0].dialog.title, "Default Private Chat");

    // 2. Switch to `work`: `TuiApp` immediately purges `default`'s dialogs, and `worker`
    // rebinds its `EngineHandle` to `work` (`cluster_b`) and loads `Work Secret Channel`.
    let sw_cmd = app.switch_namespace(ns_work.clone());
    assert!(
        app.chats.dialogs.is_empty(),
        "stale dialogs must clear immediately"
    );
    assert_eq!(app.active_namespace, ns_work);

    worker.cmd_tx.send(sw_cmd).await.expect("send switch ns");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while app.chats.dialogs.is_empty() && tokio::time::Instant::now() < deadline {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
    }
    assert_eq!(app.chats.dialogs.len(), 1);
    assert_eq!(app.chats.dialogs[0].dialog.title, "Work Secret Channel");

    // 2b. Stale updates from `default` must be ignored while `work` is active.
    app.apply_worker_update(WorkerUpdate::DialogsLoaded {
        namespace: Namespace::default(),
        dialogs: vec![],
        error: None,
    });
    app.apply_engine_event(EngineEvent::TaskAdded {
        task_id: tdl_core::TransferId::new(),
        namespace: Namespace::default(),
        kind: TransferKind::Download,
        total_bytes: 4096,
        destination: None,
    });
    assert_eq!(
        app.chats.dialogs[0].dialog.title, "Work Secret Channel",
        "stale default DialogsLoaded must not overwrite work dialogs"
    );
    assert!(
        app.transfers.live_snapshots.is_empty(),
        "stale default TaskAdded must not leak into work live_snapshots"
    );

    // 2c. Failed switch to a corrupt namespace must NOT kill `work`'s backend or strand the worker.
    let ns_broken = Namespace::new("broken").expect("broken ns");
    storage
        .save_session_split_with_proxy(
            engine.secrets(),
            &ns_broken,
            &tdl_core::AppProfile::builtin(),
            (Some(9999), None),
            &cluster_b.build_client_session().export_snapshot(),
            1_700_000_100,
        )
        .await
        .expect("seed broken session");
    storage
        .save_dc_endpoints(
            &ns_broken,
            &[tdl_storage::DcEndpointRecord {
                dc_id: 1,
                ipv4: "invalid_ipv4_addr".to_string(),
                ipv6: "[::]:0".to_string(),
                media_only_addr: None,
                cdn_addr: None,
            }],
            1_700_000_101,
        )
        .await
        .expect("corrupt broken dc endpoint");

    let fail_cmd = app.switch_namespace(ns_broken);
    worker
        .cmd_tx
        .send(fail_cmd)
        .await
        .expect("send failing switch");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while (app.active_namespace != ns_work || app.chats.dialogs.is_empty())
        && tokio::time::Instant::now() < deadline
    {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
    }
    assert_eq!(
        app.active_namespace, ns_work,
        "failed namespace switch must revert TuiApp active_namespace"
    );
    assert_eq!(
        app.chats.dialogs.len(),
        1,
        "previous namespace backend must remain live after failed switch"
    );
    assert_eq!(app.chats.dialogs[0].dialog.title, "Work Secret Channel");

    // 2d. Verify `configured_ntp` was preserved across namespace switches.
    worker
        .cmd_tx
        .send(UiCommand::RefreshNetworkDiagnostics)
        .await
        .expect("refresh net");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while app.network.doctor_report.is_none() && tokio::time::Instant::now() < deadline {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            app.apply_worker_update(upd);
        }
    }
    assert_eq!(
        app.network
            .doctor_report
            .as_ref()
            .and_then(|r| r.ntp.configured_server.as_deref()),
        Some("127.0.0.1:1"),
        "configured ntp_server must survive SwitchNamespace"
    );

    // 3. Logging out `work` purges `work` private UI state immediately and keeps it empty.
    worker
        .cmd_tx
        .send(UiCommand::Logout(None))
        .await
        .expect("send logout");
    let mut saw_logout = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_logout && tokio::time::Instant::now() < deadline {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
        {
            if let WorkerUpdate::LoggedOut(ref summary) = upd {
                assert_eq!(summary.namespace, ns_work);
                saw_logout = true;
            }
            app.apply_worker_update(upd);
        }
    }
    assert!(saw_logout, "expected LoggedOut for work namespace");
    assert!(
        app.chats.dialogs.is_empty(),
        "LoggedOut must purge active namespace private dialogs"
    );
    assert!(app.transfers.persisted_tasks.is_empty());
    assert!(app.transfers.live_snapshots.is_empty());

    // Drain any follow-up worker updates (AccountsLoaded, TasksLoaded) and confirm dialogs stay empty.
    while let Ok(Some(upd)) =
        tokio::time::timeout(Duration::from_millis(80), worker.update_rx.recv()).await
    {
        app.apply_worker_update(upd);
    }
    assert!(app.chats.dialogs.is_empty());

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

#[tokio::test]
async fn worker_rejects_upload_and_forward_resume_without_mutating_task() {
    let (_tmp, engine, storage) = setup_test_engine(None).await;
    let cancel = CancelToken::new();
    let mut worker = spawn_worker(
        Arc::clone(&engine),
        storage.clone(),
        TuiConfig::default(),
        cancel.clone(),
    );

    for kind in [TransferKind::Upload, TransferKind::Forward] {
        let mut task = TransferTask::new(Namespace::default(), kind, 100, 1_700_000_010);
        task.state = TransferState::Paused;
        task.destination = Some(PathBuf::from("source.bin"));
        storage.upsert_task(&task).await.expect("upsert task");
        worker
            .cmd_tx
            .send(UiCommand::ResumeTask(task.id))
            .await
            .expect("send resume");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        let mut saw_rejection = false;
        while !saw_rejection && tokio::time::Instant::now() < deadline {
            if let Ok(Some(WorkerUpdate::StatusBanner {
                is_error, message, ..
            })) = tokio::time::timeout(Duration::from_millis(200), worker.update_rx.recv()).await
            {
                saw_rejection = is_error && message.contains("isn't supported");
            }
        }
        assert!(
            saw_rejection,
            "missing unsupported-resume banner for {kind:?}"
        );
        let after = storage.get_task(task.id).await.expect("get").expect("task");
        assert_eq!(after.state, TransferState::Paused);
    }

    cancel.cancel();
    let _ = worker.join_handle.await;
}

#[tokio::test]
async fn worker_resume_serializes_with_pause_cancel_and_duplicate_resume() {
    let cluster = MockTelegramCluster::start().await;
    let payload = vec![0x3d; 64 * 1024];
    let loc = cluster.seed_file(9101, payload.clone()).await;
    let (tmp, engine, backend, storage) = setup_test_engine_with_backend(Some(&cluster)).await;
    let cancel = CancelToken::new();
    let mut worker = spawn_worker(
        Arc::clone(&engine),
        storage.clone(),
        TuiConfig {
            download_dir: tmp.path().to_path_buf(),
            ..TuiConfig::default()
        },
        cancel.clone(),
    );

    let seed_paused = |name: &str| {
        let mut task = TransferTask::new(
            Namespace::default(),
            TransferKind::Download,
            payload.len() as u64,
            1_700_000_020,
        );
        let paths = tdl_engine::resolve_download_paths(
            tmp.path(),
            std::path::Path::new(name),
            task.id,
            false,
        )
        .expect("download paths");
        let dest = paths.final_path.as_path().to_owned();
        let part = paths.part_path.as_path().to_owned();
        std::fs::write(&part, b"partial").expect("write .part");
        task.state = TransferState::Paused;
        task.destination = Some(dest.clone());
        task.staging_path = Some(part.clone());
        task.media = Some(MediaDescriptor {
            file_name: Some(name.to_string()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(payload.len() as u64),
            location: loc.clone(),
            origin: OriginRef::Message {
                peer: PeerRefData {
                    kind: PeerIdKind::Channel,
                    id: 1,
                    access_hash: Some(1),
                },
                message_id: 1,
            },
        });
        (task, dest, part)
    };

    // 0) Resume of a paused download whose destination is occupied must surface the conflict
    //    and leave the task Paused with its .part untouched (never stuck Queued).
    let (blocked, dest, part) = seed_paused("occupied.bin");
    storage.upsert_task(&blocked).await.expect("seed");
    std::fs::write(&dest, b"existing").expect("occupy");
    worker
        .cmd_tx
        .send(UiCommand::ResumeTask(blocked.id))
        .await
        .expect("resume");
    tokio::time::timeout(Duration::from_secs(4), async {
        while let Some(msg) = worker.update_rx.recv().await {
            if matches!(msg, WorkerUpdate::StatusBanner {
                is_error: true,
                ref message,
                ..
            } if message.contains("already exists"))
            {
                return;
            }
        }
        panic!("updates closed");
    })
    .await
    .expect("error banner");
    assert_eq!(
        storage
            .get_task(blocked.id)
            .await
            .expect("get")
            .expect("task")
            .state,
        TransferState::Paused
    );
    assert_eq!(std::fs::read(dest).expect("file"), b"existing");
    assert!(part.exists());

    // 1) Duplicate ResumeTask back-to-back must complete cleanly with zero error banners.
    let (dup_task, dup_dest, _) = seed_paused("dup-resume.bin");
    storage.upsert_task(&dup_task).await.expect("seed dup");
    worker
        .cmd_tx
        .send(UiCommand::ResumeTask(dup_task.id))
        .await
        .expect("send resume 1");
    worker
        .cmd_tx
        .send(UiCommand::ResumeTask(dup_task.id))
        .await
        .expect("send resume 2");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut error_banners = Vec::new();
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(upd)) =
            tokio::time::timeout(Duration::from_millis(80), worker.update_rx.recv()).await
            && let WorkerUpdate::StatusBanner {
                is_error: true,
                message,
                ..
            } = upd
        {
            error_banners.push(message);
        }
        if storage
            .get_task(dup_task.id)
            .await
            .expect("get dup")
            .is_some_and(|t| t.state == TransferState::Completed)
        {
            break;
        }
    }
    while let Ok(Some(upd)) =
        tokio::time::timeout(Duration::from_millis(60), worker.update_rx.recv()).await
    {
        if let WorkerUpdate::StatusBanner {
            is_error: true,
            message,
            ..
        } = upd
        {
            error_banners.push(message);
        }
    }
    assert_eq!(
        storage
            .get_task(dup_task.id)
            .await
            .expect("get dup")
            .expect("row")
            .state,
        TransferState::Completed
    );
    assert_eq!(std::fs::read(&dup_dest).expect("read dup"), payload);
    assert!(
        error_banners.is_empty(),
        "duplicate ResumeTask must not emit error banners: {error_banners:?}"
    );

    // 2) With chunk latency, ResumeTask immediately followed by PauseTask must preserve FIFO order
    //    and deterministically settle to Paused (never run to Completed or emit error banners).
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(250)))
        .await;
    let (pause_task, _, _) = seed_paused("resume-pause.bin");
    storage.upsert_task(&pause_task).await.expect("seed pause");
    worker
        .cmd_tx
        .send(UiCommand::ResumeTask(pause_task.id))
        .await
        .expect("send resume");
    worker
        .cmd_tx
        .send(UiCommand::PauseTask(pause_task.id))
        .await
        .expect("send pause");
    let settle_until = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut saw_pause_banner = false;
    while tokio::time::Instant::now() < settle_until {
        match tokio::time::timeout(Duration::from_millis(120), worker.update_rx.recv()).await {
            Ok(Some(WorkerUpdate::StatusBanner {
                is_error: true,
                message,
                ..
            })) => panic!("unexpected error banner during Resume->Pause: {message}"),
            Ok(Some(WorkerUpdate::StatusBanner {
                is_error: false,
                message,
                ..
            })) => {
                if message.starts_with("Paused ") {
                    saw_pause_banner = true;
                }
            }
            Ok(Some(_)) => {}
            Err(_) | Ok(None) => {
                if saw_pause_banner {
                    break;
                }
            }
        }
    }
    assert!(saw_pause_banner, "expected Paused banner");
    // Give any misordered download a full chunk-delay window to prove it was not started.
    tokio::time::sleep(Duration::from_millis(350)).await;
    let pause_state = storage
        .get_task(pause_task.id)
        .await
        .expect("get pause")
        .expect("row")
        .state;
    assert_eq!(
        pause_state,
        TransferState::Paused,
        "Resume->Pause must settle strictly to Paused"
    );

    // 3) ResumeTask immediately followed by CancelTask must deterministically settle to Canceled
    //    with `.part` deleted and zero error banners.
    let (cancel_task, _, cancel_part) = seed_paused("resume-cancel.bin");
    let unrelated = tmp.path().join("resume-cancel.bin.part");
    std::fs::write(&unrelated, b"unrelated").expect("other file");
    storage
        .upsert_task(&cancel_task)
        .await
        .expect("seed cancel");
    worker
        .cmd_tx
        .send(UiCommand::ResumeTask(cancel_task.id))
        .await
        .expect("send resume");
    worker
        .cmd_tx
        .send(UiCommand::CancelTask(cancel_task.id))
        .await
        .expect("send cancel");
    let settle_until = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut saw_cancel_banner = false;
    while tokio::time::Instant::now() < settle_until {
        match tokio::time::timeout(Duration::from_millis(120), worker.update_rx.recv()).await {
            Ok(Some(WorkerUpdate::StatusBanner {
                is_error: true,
                message,
                ..
            })) => panic!("Resume->Cancel must emit zero error banners, got: {message}"),
            Ok(Some(WorkerUpdate::StatusBanner {
                is_error: false,
                message,
                ..
            })) => {
                if message.starts_with("Canceled ") {
                    saw_cancel_banner = true;
                }
            }
            Ok(Some(_)) => {}
            Err(_) | Ok(None) => {
                if saw_cancel_banner && matches!(cancel_part.try_exists(), Ok(false)) {
                    break;
                }
            }
        }
    }
    assert!(saw_cancel_banner, "expected Canceled banner");
    let cancel_state = storage
        .get_task(cancel_task.id)
        .await
        .expect("get cancel")
        .expect("row")
        .state;
    assert_eq!(
        cancel_state,
        TransferState::Canceled,
        "Resume->Cancel must settle strictly to Canceled"
    );
    assert!(
        !cancel_part
            .try_exists()
            .expect("check canceled staging file")
    );
    assert_eq!(
        std::fs::read(unrelated).expect("keep other file"),
        b"unrelated"
    );

    cancel.cancel();
    let _ = worker.join_handle.await;
    (*engine).clone().shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn worker_resume_keeps_rewrite_policy() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRtest".to_vec();
    cluster.seed_file(9103, png.clone()).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 51,
            peer_id: 2001,
            grouped_id: None,
            text: "png".into(),
            file_id: 9103,
            file_name: "file.bin".into(),
            dc_id: 1,
        })
        .await;
    let (tmp, engine, backend, storage) = setup_test_engine_with_backend(Some(&cluster)).await;

    // --rewrite-ext stages file.bin, sniffs PNG, then fails to publish because
    // file.png is occupied; the staged bytes and Failed task keep the rewrite
    // policy for a later resume.
    std::fs::write(tmp.path().join("file.png"), b"existing").expect("occupy png");
    engine
        .submit_download(
            DownloadOptions {
                dir: tmp.path().to_path_buf(),
                sources: vec!["https://t.me/c/2001/51".into()],
                template: "file.bin".into(),
                rewrite_ext: true,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect_err("rewrite target file.png is occupied");
    let task = storage
        .list_tasks(None, None)
        .await
        .expect("list")
        .into_iter()
        .find(|t| t.state == TransferState::Failed)
        .expect("failed task");
    assert!(
        task.destination
            .as_deref()
            .is_some_and(|p| p.ends_with("file.bin")),
        "destination stays the original name: {:?}",
        task.destination
    );
    let staged = task.staging_path.clone().expect("staging path");

    let cancel = CancelToken::new();
    let mut worker = spawn_worker(
        Arc::clone(&engine),
        storage.clone(),
        TuiConfig {
            download_dir: tmp.path().to_path_buf(),
            ..TuiConfig::default()
        },
        cancel.clone(),
    );

    // 1) Resume must keep --rewrite-ext: the occupied file.png errors instead of
    //    silently publishing file.bin without rewriting.
    worker
        .cmd_tx
        .send(UiCommand::ResumeTask(task.id))
        .await
        .expect("resume");
    let mut saw_exists = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !saw_exists {
        if let Ok(Some(WorkerUpdate::StatusBanner {
            is_error: true,
            message,
            ..
        })) = tokio::time::timeout(Duration::from_millis(120), worker.update_rx.recv()).await
            && message.contains("already exists")
        {
            saw_exists = true;
        }
        if storage
            .get_task(task.id)
            .await
            .expect("get")
            .is_some_and(|t| t.state == TransferState::Completed)
        {
            break;
        }
    }
    assert!(
        saw_exists,
        "resume without the rewrite policy would publish file.bin instead of failing on file.png"
    );
    let resumed = storage.get_task(task.id).await.expect("get").expect("row");
    assert_eq!(resumed.state, TransferState::Failed);
    let bm = storage
        .get_bitmap_with_crc(task.id)
        .await
        .expect("bitmap")
        .expect("stored bitmap")
        .0;
    assert!(bm.is_complete(), "staged bytes remain fully downloaded");
    assert!(staged.exists());
    assert!(!tmp.path().join("file.bin").exists());
    assert_eq!(
        std::fs::read(tmp.path().join("file.png")).expect("png"),
        b"existing"
    );

    // 2) Freeing file.png lets the same rewrite-aware resume publish there.
    std::fs::rename(tmp.path().join("file.png"), tmp.path().join("previous.png"))
        .expect("move aside");
    worker
        .cmd_tx
        .send(UiCommand::ResumeTask(task.id))
        .await
        .expect("resume again");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if storage
            .get_task(task.id)
            .await
            .expect("get")
            .is_some_and(|t| t.state == TransferState::Completed)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "second resume did not complete"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert_eq!(
        std::fs::read(tmp.path().join("file.png")).expect("png"),
        png
    );
    assert!(!tmp.path().join("file.bin").exists());
    assert!(
        storage
            .get_app_metadata(&format!("download_rewrite:{}", task.id))
            .await
            .expect("meta")
            .is_none(),
        "terminal cleanup must drop the rewrite flag"
    );

    cancel.cancel();
    let _ = worker.join_handle.await;
    (*engine).clone().shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
