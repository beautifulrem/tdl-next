use super::*;
use tdl_core::AppConfig;
use tdl_engine::EngineConfig;
use tdl_storage::{SecretBackendMode, SecretStore};

async fn open_stores(tmp: &tempfile::TempDir) -> (StorageHandle, SecretStore) {
    let storage = StorageHandle::open_in_dir(tmp.path())
        .await
        .expect("storage");
    let secrets =
        SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("secrets");
    (storage, secrets)
}

async fn dialog_engine(
    tmp: &tempfile::TempDir,
    hook: Arc<dyn tdl_testkit::InMemHooks>,
) -> EngineHandle {
    let backend = Arc::new(tdl_testkit::InMemBackend::with_hooks(1, hook));
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: tmp.path().to_owned(),
        ..Default::default()
    })
    .expect("config");
    let (storage, secrets) = open_stores(tmp).await;
    EngineHandle::open(cfg, storage, secrets, backend.clone(), backend)
        .await
        .expect("engine")
}

struct Offline;
impl tdl_testkit::InMemHooks for Offline {}

#[tokio::test]
async fn failed_skip_can_be_retried_and_success_is_confirmed_on_disk() {
    use crate::tests::{mono_app, release_offer};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let dir = tempfile::tempdir().expect("tempdir");
    let engine = dialog_engine(&dir, Arc::new(Offline)).await;
    let storage = engine.storage().clone();
    // A silent channel keeps the startup check offline.
    let notifier = UpdateNotifier::new(
        engine.config().app.clone(),
        "0.1.6",
        tdl_engine::InstallChannel::Container,
    );
    let config = TuiConfig {
        update_notifier: Some(notifier.clone()),
        ..Default::default()
    };
    let cancel = CancelToken::new();
    let mut worker = spawn_worker(Arc::new(engine), storage.clone(), config, cancel.clone());
    let mut app = mono_app();
    app.apply_worker_update(release_offer("0.1.7"));
    std::fs::create_dir(notifier.state_path()).expect("block notice write");
    for failed in [true, false] {
        app.show_update = true;
        let cmd = app
            .handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE))
            .expect("skip");
        worker.cmd_tx.send(cmd).await.expect("send");
        let outcome = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let update = worker.update_rx.recv().await.expect("worker running");
                if matches!(update, WorkerUpdate::UpdateSkipFinished { .. }) {
                    break update;
                }
            }
        })
        .await
        .expect("skip result");
        app.apply_worker_update(outcome);
        assert_eq!(app.status.as_ref().expect("status").is_error, failed);
        assert_eq!(app.update.is_some(), failed);
        if failed {
            std::fs::remove_dir(notifier.state_path()).expect("enable writes");
        } else {
            assert_eq!(notifier.state().skipped.as_deref(), Some("0.1.7"));
        }
    }
    cancel.cancel();
    worker.join_handle.await.expect("worker");
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn failed_background_task_is_reported_and_the_worker_stays_responsive() {
    #[derive(Default)]
    struct Once(std::sync::atomic::AtomicBool);
    #[tdl_protocol::async_trait]
    impl tdl_testkit::InMemHooks for Once {
        async fn on_list_dialogs(
            &self,
        ) -> Option<Result<Vec<tdl_protocol::DialogSummary>, tdl_protocol::ProtocolError>> {
            assert!(
                self.0.swap(true, std::sync::atomic::Ordering::Relaxed),
                "first call"
            );
            Some(Ok(Vec::new()))
        }
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let engine = dialog_engine(&tmp, Arc::new(Once::default())).await;
    let storage = engine.storage().clone();
    let cancel = CancelToken::new();
    let mut worker = spawn_worker(
        Arc::new(engine),
        storage.clone(),
        TuiConfig::default(),
        cancel.clone(),
    );

    tokio::time::timeout(Duration::from_secs(3), async {
        worker
            .cmd_tx
            .send(UiCommand::LoadDialogs)
            .await
            .expect("query");
        let mut retried = false;
        loop {
            match worker.update_rx.recv().await.expect("worker still running") {
                WorkerUpdate::StatusBanner {
                    is_error: true,
                    message,
                    ..
                } => {
                    assert!(!retried && message.contains("background task"));
                    assert!(!message.contains("first call"));
                    retried = true;
                    worker
                        .cmd_tx
                        .send(UiCommand::LoadDialogs)
                        .await
                        .expect("retry");
                }
                WorkerUpdate::DialogsLoaded { error, .. } => {
                    assert!(retried && error.is_none());
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("error followed by a successful retry");
    cancel.cancel();
    worker.join_handle.await.expect("worker");
    storage.shutdown().await.expect("shutdown");
}

fn test_context(engine: EngineHandle) -> (Ctx, mpsc::Receiver<WorkerUpdate>) {
    let (tx, rx) = mpsc::channel(4);
    let ctx = Ctx {
        storage: engine.storage().clone(),
        ns: engine.config().app.namespace.clone(),
        ns_cancel: CancelToken::new(),
        engine: Arc::new(engine),
        tx,
        history_limit: 10,
        task_ops: Arc::default(),
        task_refresh: Arc::default(),
        dialog_refresh: Arc::default(),
        diagnostic_refresh: Arc::default(),
        account_refresh: Arc::default(),
        session_recheck: Arc::default(),
    };
    (ctx, rx)
}

#[tokio::test]
async fn failed_pause_reports_the_published_download() {
    use tdl_engine::{DownloadSummary, EngineError, KernelDownloadResult};

    let tmp = tempfile::tempdir().expect("tempdir");
    let (ctx, mut rx) = test_context(dialog_engine(&tmp, Arc::new(Offline)).await);
    let err = EngineError::PartialDownload {
        source: Box::new(EngineError::Storage("pause refused".into())),
        summary: Box::new(DownloadSummary {
            completed: vec![KernelDownloadResult {
                task_id: TransferId::new(),
                destination: "saved.png".into(),
                total_bytes: 3,
                resumed_bytes: 0,
                mtime: None,
                sync_error: Some(Box::new(EngineError::Io("sync failed".into()))),
                file_only_sync: false,
            }],
            ..Default::default()
        }),
    };
    commands::report_download(&ctx, "original.bin", Err(err)).await;
    assert!(matches!(
        rx.try_recv(),
        Ok(WorkerUpdate::StatusBanner { is_error: true, message, .. })
            if message.contains("sync pending") && message.contains("saved.png")
                && message.contains("pause refused")
    ));
    ctx.storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn delayed_dialog_error_cannot_replace_a_newer_refresh() {
    #[derive(Default)]
    struct Delayed {
        entered: std::sync::atomic::AtomicBool,
        started: Notify,
        release: Notify,
    }
    #[tdl_protocol::async_trait]
    impl tdl_testkit::InMemHooks for Delayed {
        async fn on_list_dialogs(
            &self,
        ) -> Option<Result<Vec<tdl_protocol::DialogSummary>, tdl_protocol::ProtocolError>> {
            if self.entered.swap(true, std::sync::atomic::Ordering::AcqRel) {
                return Some(Ok(Vec::new()));
            }
            self.started.notify_one();
            self.release.notified().await;
            Some(Err(tdl_protocol::ProtocolError::NotFound(
                "late error".into(),
            )))
        }
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let hook = Arc::new(Delayed::default());
    let engine = dialog_engine(&tmp, hook.clone()).await;
    let storage = engine.storage().clone();
    let (ctx, mut rx) = test_context(engine);
    let mut older = Box::pin(load_dialogs(&ctx));
    tokio::select! {
        _ = hook.started.notified() => {}
        () = older.as_mut() => panic!("first query did not wait"),
    }
    tokio::time::timeout(Duration::from_secs(3), load_dialogs(&ctx))
        .await
        .expect("refresh");
    assert!(matches!(
        rx.try_recv(),
        Ok(WorkerUpdate::DialogsLoaded { error: None, .. })
    ));
    hook.release.notify_one();
    older.await;
    assert!(
        rx.try_recv().is_err(),
        "stale error replaced the newer list"
    );
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn delayed_clock_probe_cannot_replace_a_newer_diagnostic_report() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (storage, secrets) = open_stores(&tmp).await;
    let cluster = tdl_testkit::MockTelegramCluster::start().await;
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: tmp.path().to_owned(),
        mtproto_endpoint: Some(cluster.dc1_primary.addr),
        ..Default::default()
    })
    .expect("config");
    let (engine, backend) = EngineHandle::open_for_namespace(
        cfg,
        storage.clone(),
        secrets,
        Default::default(),
        &CancelToken::new(),
    )
    .await
    .expect("engine");
    let (ctx, mut rx) = test_context(engine);
    let delayed = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = delayed.local_addr().expect("address").to_string();
    let mut older = Box::pin(refresh_network(&ctx, Some(&addr)));
    let mut packet = [0; 64];
    let client = tokio::select! {
        received = delayed.recv_from(&mut packet) => received.expect("first probe").1,
        () = older.as_mut() => panic!("first probe did not wait"),
    };
    let fresh = tdl_testkit::MockNtpServer::start(500).await;
    refresh_network(&ctx, Some(&fresh.addr().to_string())).await;
    let Ok(WorkerUpdate::NetworkDiagnosticsLoaded {
        doctor: Some(report),
        ..
    }) = rx.try_recv()
    else {
        panic!("missing diagnostics");
    };
    assert!(report.ntp.probe_offset_ms.is_some());
    assert!(report.ntp.probe_error.is_none());
    delayed
        .send_to(&[0], client)
        .await
        .expect("late invalid response");
    tokio::time::timeout(Duration::from_secs(5), older)
        .await
        .expect("old probe returned");
    assert!(
        rx.try_recv().is_err(),
        "old probe error replaced the latest report"
    );
    backend.shutdown().await;
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn late_query_during_desktop_import_does_not_close_the_new_session() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (storage, secrets) = open_stores(&tmp).await;
    let cluster = tdl_testkit::MockTelegramCluster::start().await;
    let cancel = CancelToken::new();
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: tmp.path().to_owned(),
        mtproto_endpoint: Some(cluster.dc1_primary.addr),
        ..Default::default()
    })
    .expect("config");
    let open = || {
        EngineHandle::open_for_namespace(
            cfg.clone(),
            storage.clone(),
            secrets.clone(),
            Default::default(),
            &cancel,
        )
    };
    let (old, old_backend) = open().await.expect("signed out");
    let (mut ctx, mut rx) = test_context(old);
    let query = ctx.clone();
    // The import persists the session before reconnecting the worker.
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ctx.ns,
            &AppProfile::desktop(),
            (Some(1001), None),
            &cluster.build_client_session().export_snapshot(),
            100,
        )
        .await
        .expect("save imported session");
    query
        .send(WorkerUpdate::TasksLoaded {
            namespace: ctx.ns.clone(),
            tasks: Vec::new(),
        })
        .await;
    assert!(rx.try_recv().is_err(), "obsolete query published an update");
    let (new, new_backend) = open().await.expect("signed in");
    ctx.engine = Arc::new(new);
    tokio::time::timeout(Duration::from_secs(1), ctx.session_recheck.notified())
        .await
        .expect("queued revision check");
    ctx.confirm_session_change().await;
    assert!(rx.try_recv().is_err(), "the new session is current");
    ctx.engine
        .ensure_current_session()
        .await
        .expect("new session is current");
    old_backend.shutdown().await;
    new_backend.shutdown().await;
    storage.shutdown().await.expect("storage shutdown");
}
