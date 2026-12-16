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

async fn wait_for_app(
    app: &mut TuiApp,
    worker: &mut tdl_tui::WorkerHandle,
    ready: impl Fn(&TuiApp) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready(app) {
            // Publication on disk can finish without another UI update.
            if let Ok(update) =
                tokio::time::timeout(Duration::from_millis(100), worker.update_rx.recv()).await
            {
                app.apply_worker_update(update.expect("worker closed before expected state"));
            }
        }
    })
    .await
    .expect("timed out waiting for the worker to update the app");
}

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

    wait_for_app(&mut app, &mut worker, |app| {
        app.chats.dialogs_error.is_some()
    })
    .await;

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

    tokio::time::timeout(Duration::from_secs(5), async {
        while !matches!(
            worker.update_rx.recv().await.expect("startup"),
            WorkerUpdate::AccountsLoaded { .. }
        ) {}
    })
    .await
    .expect("startup AccountsLoaded");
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
mod downloads;
mod resume;
