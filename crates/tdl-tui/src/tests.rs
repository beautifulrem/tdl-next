use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

/// Deliver a worker update after the first frame, then type before the
/// next periodic draw. The single-slot channel synchronizes receipt.
async fn command_between_frames(mut app: TuiApp, update: WorkerUpdate, key: char) -> UiCommand {
    app.config.tick_rate = Duration::from_secs(60);
    app.config.metrics_poll_rate = Duration::from_millis(200);
    let mut terminal = Terminal::new(TestBackend::new(120, 36)).expect("terminal");
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(8);
    let (update_tx, update_rx) = tokio::sync::mpsc::channel(1);
    let mut worker = WorkerHandle {
        cmd_tx,
        update_rx,
        join_handle: tokio::spawn(async {}),
    };
    let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(1);
    let cancel = CancelToken::new();
    let driver = async {
        assert!(matches!(cmd_rx.recv().await, Some(UiCommand::RefreshTasks)));
        update_tx.send(update).await.expect("worker update");
        let _slot = update_tx.reserve().await.expect("update received");
        let key = KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE);
        ev_tx.send(Ok(Event::Key(key))).await.expect("key");
        loop {
            let command = cmd_rx.recv().await.expect("command");
            if !matches!(command, UiCommand::RefreshTasks) {
                cancel.cancel();
                return command;
            }
        }
    };
    let ui = run_event_loop_with_terminal(
        &mut terminal,
        &mut app,
        &mut worker,
        &cancel,
        ev_rx,
        EventSignals::none(),
    );
    let (exit, command) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(ui, driver) })
            .await
            .expect("event loop stalled");
    assert!(matches!(exit, Ok(TuiExit::Clean)));
    command
}

#[tokio::test]
async fn cancel_between_frames_targets_the_displayed_transfer() {
    use tdl_core::{Namespace, TransferKind, TransferState, TransferTask};

    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    );
    let task = |created| {
        let mut t = TransferTask::new(Namespace::default(), TransferKind::Download, 1024, created);
        t.state = TransferState::Running;
        t
    };
    let first = task(1);
    let displayed = first.id;
    app.apply_worker_update(WorkerUpdate::TasksLoaded {
        namespace: Namespace::default(),
        tasks: vec![first, task(2)],
    });
    assert_eq!(app.selected_task_id(), Some(displayed));
    let update = WorkerUpdate::EngineEvent(Box::new(tdl_engine::EngineEvent::TaskStateChanged {
        task_id: displayed,
        from: Some(TransferState::Running),
        to: TransferState::Completed,
        reason: None,
        at_ms: 3,
    }));
    let cmd = command_between_frames(app, update, 'x').await;
    assert!(
        matches!(cmd, UiCommand::CancelTask(id) if id == displayed),
        "{cmd:?}"
    );
}

#[tokio::test]
async fn update_keys_between_frames_apply_to_the_displayed_version() {
    let offer = |version: &str| {
        WorkerUpdate::UpdateAvailable(UpdateOffer {
            current: "0.1.6".into(),
            latest: version.into(),
            release_url: String::new(),
            installed_with: "release binary".into(),
            command: None,
        })
    };
    for key in ['y', 's'] {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.apply_worker_update(offer("0.1.7"));
        app.show_update = true;
        let cmd = command_between_frames(app, offer("0.1.8"), key).await;
        assert!(
            matches!((key, &cmd),
                ('y', UiCommand::InstallUpdate {version}) | ('s', UiCommand::SkipUpdate {version})
                if version == "0.1.7"
            ),
            "{cmd:?}"
        );
    }
}

#[tokio::test]
async fn qr_auto_poll_respects_expiry_and_keeps_success_until_the_next_frame() {
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    );
    app.auth.modal = Some(AuthModal::QrLogin {
        login_url: Redacted::new("tg://login?token=expired".to_string()),
        expires_unix: 1,
        status: "Waiting for scan".to_string(),
    });
    app.auth.qr_poll_token = 7;
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(1);
    let (_update_tx, update_rx) = tokio::sync::mpsc::channel(1);
    let worker = WorkerHandle {
        cmd_tx,
        update_rx,
        join_handle: tokio::spawn(async {}),
    };
    let mut last_poll = None;
    let mut last_redraw = None;

    assert!(!maybe_poll_qr(
        &mut app,
        &worker,
        false,
        &mut last_poll,
        &mut last_redraw,
    ));
    assert!(cmd_rx.try_recv().is_err(), "expired QR must not be polled");

    app.auth.modal = Some(AuthModal::QrLogin {
        login_url: Redacted::new("tg://login?token=fresh".to_string()),
        expires_unix: i32::MAX,
        status: "Waiting for scan".to_string(),
    });
    worker
        .cmd_tx
        .try_send(UiCommand::RefreshTasks)
        .expect("fill queue");
    maybe_poll_qr(&mut app, &worker, false, &mut last_poll, &mut last_redraw);
    assert!(!app.auth_pending(), "unsent poll must be retried");
    assert!(matches!(cmd_rx.try_recv(), Ok(UiCommand::RefreshTasks)));
    assert!(maybe_poll_qr(
        &mut app,
        &worker,
        false,
        &mut last_poll,
        &mut last_redraw,
    ));
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(UiCommand::LoginQrStep {
            req_id: 7,
            background: true
        })
    ));
    // Success may already have been persisted and buffered for drawing.
    // Enter must not issue another login and invalidate this reply.
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .is_none()
    );
    app.apply_worker_update(WorkerUpdate::AuthQrStep {
        namespace: app.active_namespace.clone(),
        req_id: 7,
        step: tdl_engine::QrStepOutcome::Success(tdl_engine::AuthSessionInfo {
            namespace: app.active_namespace.clone(),
            user_id: 123,
            username: None,
            first_name: None,
            last_name: None,
            is_bot: false,
            home_dc: 1,
        }),
    });
    assert!(app.auth.modal.is_none());
    assert!(!app.auth_pending());
    assert!(
        app.status
            .is_some_and(|s| !s.is_error && s.message.contains("succeeded"))
    );
}

#[tokio::test]
async fn event_loop_handles_closed_worker_channel_without_spinning_and_processes_keys()
-> Result<(), Box<dyn std::error::Error>> {
    let cfg = TuiConfig {
        tick_rate: Duration::from_millis(20),
        metrics_poll_rate: Duration::from_millis(200),
        ..TuiConfig::default()
    };
    let mut app = TuiApp::new(cfg.clone(), TuiTheme::from_mode(TuiColorMode::Mono));
    let mut terminal = Terminal::new(TestBackend::new(80, 24))?;

    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(8);
    let (update_tx, update_rx) = tokio::sync::mpsc::channel(8);
    drop(update_tx);
    let mut worker = WorkerHandle {
        cmd_tx,
        update_rx,
        join_handle: tokio::spawn(async {}),
    };

    let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(8);
    let cancel = CancelToken::new();
    let ev_tx_bg = ev_tx.clone();

    let driver = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = ev_tx_bg
            .send(Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('2'),
                KeyModifiers::NONE,
            ))))
            .await;
        let _ = ev_tx_bg
            .send(Ok(Event::Key(KeyEvent::new(
                KeyCode::Char('q'),
                KeyModifiers::NONE,
            ))))
            .await;
    });

    let res = tokio::time::timeout(
        Duration::from_secs(2),
        run_event_loop_with_terminal(
            &mut terminal,
            &mut app,
            &mut worker,
            &cancel,
            ev_rx,
            EventSignals::none(),
        ),
    )
    .await??;

    assert!(driver.await.is_ok());
    assert!(matches!(res, TuiExit::Clean));
    assert_eq!(app.active_view, TuiView::Queue);
    // After `worker_closed` is set, metrics_interval stops dispatching refreshes.
    assert!(cmd_rx.try_recv().is_err());
    drop(ev_tx);
    Ok(())
}

/// The loop paints the first frame itself, so a failing first draw ends the loop and
/// still reaches the worker shutdown after it.
#[tokio::test]
async fn event_loop_paints_the_first_frame_without_input() -> Result<(), Box<dyn std::error::Error>>
{
    let cfg = TuiConfig {
        tick_rate: Duration::from_millis(20),
        ..TuiConfig::default()
    };
    let mut app = TuiApp::new(cfg.clone(), TuiTheme::from_mode(TuiColorMode::Mono));
    let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
    let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel(8);
    let (_update_tx, update_rx) = tokio::sync::mpsc::channel(8);
    let mut worker = WorkerHandle {
        cmd_tx,
        update_rx,
        join_handle: tokio::spawn(async {}),
    };
    let (_ev_tx, ev_rx) = tokio::sync::mpsc::channel(8);
    let cancel = CancelToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        stop.cancel();
    });

    let exit = run_event_loop_with_terminal(
        &mut terminal,
        &mut app,
        &mut worker,
        &cancel,
        ev_rx,
        EventSignals::none(),
    )
    .await?;
    assert!(matches!(exit, TuiExit::Clean));
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(screen.contains("Transfers"), "no first frame:\n{screen}");
    Ok(())
}

/// Tick periods that would overflow the monotonic clock when scheduling are rejected
/// up front instead of panicking inside Tokio's timer.
#[tokio::test]
async fn event_loop_rejects_unrepresentable_periods() -> Result<(), Box<dyn std::error::Error>> {
    for (tick_rate, metrics_poll_rate, field) in [
        (Duration::MAX, Duration::from_secs(1), "tick_rate"),
        (
            Duration::from_millis(100),
            Duration::MAX,
            "metrics_poll_rate",
        ),
    ] {
        let cfg = TuiConfig {
            tick_rate,
            metrics_poll_rate,
            ..TuiConfig::default()
        };
        let mut app = TuiApp::new(cfg, TuiTheme::from_mode(TuiColorMode::Mono));
        let mut terminal = Terminal::new(TestBackend::new(80, 24))?;

        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel(8);
        let (update_tx, update_rx) = tokio::sync::mpsc::channel(8);
        drop(update_tx);
        let mut worker = WorkerHandle {
            cmd_tx,
            update_rx,
            join_handle: tokio::spawn(async {}),
        };

        let (ev_tx, ev_rx) = tokio::sync::mpsc::channel(8);
        let cancel = CancelToken::new();
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_terminal(
                &mut terminal,
                &mut app,
                &mut worker,
                &cancel,
                ev_rx,
                EventSignals::none(),
            ),
        )
        .await?;
        assert!(
            matches!(res, Err(TuiError::Io(ref err)) if err.kind() == std::io::ErrorKind::InvalidInput && err.to_string().contains(field)),
            "{res:?}"
        );
        drop(ev_tx);
    }
    Ok(())
}

/// A switch the busy worker queue drops must not leave the UI on an account the worker
/// never moved to, holding every later switch until that account confirms.
#[tokio::test]
async fn a_dropped_account_switch_returns_the_ui_to_the_worker_account() {
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    );
    let start = app.active_namespace.clone();
    let other = tdl_core::Namespace::new("other").expect("namespace");
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(1);
    cmd_tx
        .try_send(UiCommand::RefreshTasks)
        .expect("fill the queue");
    let (_update_tx, update_rx) = tokio::sync::mpsc::channel(1);
    let worker = WorkerHandle {
        cmd_tx,
        update_rx,
        join_handle: tokio::spawn(async {}),
    };
    let mut worker_closed = false;

    let cmd = app.switch_namespace(other.clone());
    dispatch_user_command(&worker, &mut app, &mut worker_closed, cmd).await;
    assert_eq!(app.active_namespace, start);
    assert!(app.accounts.switching_from.is_none());
    assert!(!app.chats.dialogs_loading);
    assert!(app.status.as_ref().is_some_and(|s| s.is_error));
    assert!(matches!(cmd_rx.try_recv(), Ok(UiCommand::RefreshTasks)));
    assert!(
        cmd_rx.try_recv().is_err(),
        "the switch never reached the worker"
    );

    // With room in the queue the retry is sent and waits for the worker to confirm.
    let cmd = app.switch_namespace(other.clone());
    dispatch_user_command(&worker, &mut app, &mut worker_closed, cmd).await;
    assert_eq!(app.active_namespace, other);
    assert_eq!(app.accounts.switching_from, Some(start));
    assert!(matches!(cmd_rx.try_recv(), Ok(UiCommand::SwitchNamespace(ns)) if ns == other));
}

#[tokio::test]
async fn a_dropped_sign_in_command_can_be_retried_without_closing_the_dialog() {
    let mut app = TuiApp::new(
        TuiConfig::default(),
        TuiTheme::from_mode(TuiColorMode::Mono),
    );
    app.auth.modal = Some(AuthModal::PhoneInput {
        phone: "+15555550100".into(),
    });
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(1);
    cmd_tx
        .try_send(UiCommand::RefreshTasks)
        .expect("fill queue");
    let (_update_tx, update_rx) = tokio::sync::mpsc::channel(1);
    let worker = WorkerHandle {
        cmd_tx,
        update_rx,
        join_handle: tokio::spawn(async {}),
    };
    let mut worker_closed = false;
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let cmd = app.handle_key(enter).expect("submit sign-in");
    assert!(app.auth_pending());
    dispatch_user_command(&worker, &mut app, &mut worker_closed, cmd).await;
    assert!(!app.auth_pending());
    assert!(matches!(cmd_rx.try_recv(), Ok(UiCommand::RefreshTasks)));
    let retry = app.handle_key(enter).expect("retry sign-in");
    dispatch_user_command(&worker, &mut app, &mut worker_closed, retry).await;
    assert!(app.auth_pending());
    assert!(
        matches!(cmd_rx.try_recv(), Ok(UiCommand::LoginCodeStart { phone, .. }) if phone == "+15555550100")
    );
}

/// Quitting while a Telegram read hangs (here a stalled `messages.getDialogs`) must still
/// let the worker finish its exit sequence and flush storage rather than be aborted
/// mid-drain.
#[tokio::test]
async fn shutdown_worker_lets_the_worker_flush_while_a_read_hangs() {
    use tdl_core::{AppConfig, TransferKind, TransferState, TransferTask};
    use tdl_engine::EngineConfig;
    use tdl_protocol::{BackendConfig, MediaPool, MtprotoBackend};
    use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
    use tdl_testkit::{GenericFaultAction, GenericFaultRule, MockTelegramCluster};

    let cluster = MockTelegramCluster::start().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&tmp.path().join("state")))
        .await
        .expect("open storage");
    let secrets = SecretStore::open(
        &tmp.path().join("state"),
        SecretBackendMode::EncryptedFileOnly,
    )
    .expect("open secrets");
    let app = AppConfig::default();
    let backend = Arc::new(
        GrammersBackend::connect(
            cluster.build_client_session(),
            BackendConfig {
                max_lanes_per_dc: app.pool_size,
                ..BackendConfig::default()
            },
        )
        .await
        .expect("connect backend"),
    );
    let engine = Arc::new(
        EngineHandle::open(
            EngineConfig::from_app_config(app).expect("engine config"),
            storage,
            secrets,
            Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
            backend as Arc<dyn MediaPool>,
        )
        .await
        .expect("open engine"),
    );

    // The worker's own storage only flushes when asked to.
    let mut opts = StorageOptions::in_data_dir(&tmp.path().join("worker"));
    opts.bitmap_flush_interval = Duration::from_secs(60);
    opts.bitmap_flush_batch_size = 1000;
    let worker_storage = StorageHandle::open(opts)
        .await
        .expect("open worker storage");
    let mut task = TransferTask::new(
        tdl_core::Namespace::default(),
        TransferKind::Download,
        1_048_576,
        1_700_000_000,
    );
    task.state = TransferState::Paused;
    worker_storage.upsert_task(&task).await.expect("seed task");

    let worker_cancel = CancelToken::new();
    let worker = spawn_worker(
        engine,
        worker_storage.clone(),
        TuiConfig::default(),
        worker_cancel.clone(),
    );
    cluster
        .faults
        .update(|f| {
            f.generic_rules.push(GenericFaultRule {
                rpc_name: "messages.getDialogs".to_string(),
                dc_id: None,
                file_id: None,
                participant_filter: None,
                action: GenericFaultAction::Stall,
                remaining: Some(1),
                code: 420,
                message: String::new(),
                stall_ms: 10_000,
                then_rules: Vec::new(),
            });
        })
        .await;
    worker
        .cmd_tx
        .send(UiCommand::LoadDialogs)
        .await
        .expect("send load dialogs");
    tokio::time::sleep(Duration::from_millis(300)).await;
    worker_storage
        .mark_chunk_done(task.id, 1_048_576, 0, 262_144, None, 1_700_000_010)
        .await
        .expect("mark chunk");
    assert_eq!(worker_storage.metrics().pending_overlay_bitmaps, 1);

    shutdown_worker_handle(&worker_cancel, worker).await;
    assert_eq!(
        worker_storage.metrics().pending_overlay_bitmaps,
        0,
        "the worker must reach its storage flush before shutdown gives up on it"
    );
    worker_storage.shutdown().await.expect("shutdown storage");
}

#[tokio::test]
async fn shutdown_worker_handle_unblocks_worker_when_update_channel_is_full() {
    use tdl_core::{
        AppConfig, MediaDescriptor, Namespace, OriginRef, TransferKind, TransferState, TransferTask,
    };
    use tdl_engine::{EngineConfig, KernelDownloadRequest};
    use tdl_protocol::{MediaPool, MtprotoBackend};
    use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};

    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = Arc::new(tdl_testkit::InMemBackend::new(1024));
    let engine_storage =
        StorageHandle::open(StorageOptions::in_data_dir(&tmp.path().join("engine")))
            .await
            .expect("open engine storage");
    let secrets =
        SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let engine = Arc::new(
        EngineHandle::open(
            EngineConfig::from_app_config(AppConfig {
                data_dir: tmp.path().to_path_buf(),
                ..AppConfig::default()
            })
            .expect("engine config"),
            engine_storage,
            secrets,
            Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
            Arc::clone(&backend) as Arc<dyn MediaPool>,
        )
        .await
        .expect("open engine"),
    );

    let mut opts = StorageOptions::in_data_dir(&tmp.path().join("worker"));
    opts.bitmap_flush_interval = Duration::from_secs(60);
    opts.bitmap_flush_batch_size = 1000;
    let worker_storage = StorageHandle::open(opts)
        .await
        .expect("open worker storage");
    let mut task = TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        1_048_576,
        1_700_000_000,
    );
    task.state = TransferState::Paused;
    worker_storage.upsert_task(&task).await.expect("seed task");

    let worker_cancel = CancelToken::new();
    let worker = spawn_worker(
        Arc::clone(&engine),
        worker_storage.clone(),
        TuiConfig::default(),
        worker_cancel.clone(),
    );

    // Saturate the worker's bounded update channel without draining `worker.update_rx`,
    // then emit real engine events so `Worker::on_event` blocks in `tx.send(...).await`.
    for _ in 0..90 {
        worker
            .cmd_tx
            .send(UiCommand::RefreshAll)
            .await
            .expect("send refresh");
    }
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir).expect("create out dir");
    let _ = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: MediaDescriptor {
                    file_name: Some("tiny.bin".to_string()),
                    mime_type: None,
                    size: Some(1024),
                    location: backend.doc_location(1),
                    origin: OriginRef::Unknown,
                },
                base_dir: out_dir,
                relative_path: std::path::PathBuf::from("tiny.bin"),
                create_base_dir: false,
                overwrite: true,
                restart: true,
                pause_on_cancel: false,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("tiny download");
    tokio::time::sleep(Duration::from_millis(50)).await;

    worker_storage
        .mark_chunk_done(task.id, 1_048_576, 0, 262_144, None, 1_700_000_010)
        .await
        .expect("mark chunk");
    assert_eq!(worker_storage.metrics().pending_overlay_bitmaps, 1);

    shutdown_worker_handle(&worker_cancel, worker).await;
    assert_eq!(
        worker_storage.metrics().pending_overlay_bitmaps,
        0,
        "dropping update_rx before shutdown must unblock send().await so storage flushes"
    );
    worker_storage.shutdown().await.expect("shutdown storage");
    if let Ok(eng) = Arc::try_unwrap(engine) {
        eng.shutdown().await.expect("shutdown engine");
    }
}

#[tokio::test]
async fn shutdown_worker_aborts_and_awaits_timed_out_task() {
    let held = Arc::new(());
    let held_in_worker = Arc::clone(&held);
    let worker_cancel = CancelToken::new();
    let mut join_handle = tokio::spawn(async move {
        let _keep = held_in_worker;
        std::future::pending::<()>().await;
    });

    shutdown_worker(&worker_cancel, &mut join_handle).await;
    assert!(worker_cancel.is_cancelled());
    assert_eq!(
        Arc::strong_count(&held),
        1,
        "stalled worker task must be aborted and dropped before shutdown_worker returns"
    );
}
