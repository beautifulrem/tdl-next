use super::*;
use tdl_core::{AppConfig, Namespace, TransferKind, TransferState, TransferTask};
use tdl_engine::EngineConfig;
use tdl_protocol::{MediaPool, MtprotoBackend};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};

async fn start_worker(
    tmp: &tempfile::TempDir,
    engine: Arc<EngineHandle>,
) -> (StorageHandle, TransferTask, CancelToken, WorkerHandle) {
    // The worker's own storage only flushes when asked to.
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
        engine,
        worker_storage.clone(),
        TuiConfig::default(),
        worker_cancel.clone(),
    );
    (worker_storage, task, worker_cancel, worker)
}

async fn assert_flush_on_exit(
    worker_storage: StorageHandle,
    task: TransferTask,
    worker_cancel: CancelToken,
    worker: WorkerHandle,
) {
    worker_storage
        .mark_chunk_done(task.id, 1_048_576, 0, 262_144, None, 1_700_000_010)
        .await
        .expect("mark chunk");
    assert_eq!(worker_storage.metrics().pending_overlay_bitmaps, 1);

    shutdown_worker_handle(&worker_cancel, worker)
        .await
        .expect("stop worker");
    assert_eq!(
        worker_storage.metrics().pending_overlay_bitmaps,
        0,
        "the worker must flush pending progress during shutdown"
    );
    worker_storage.shutdown().await.expect("shutdown storage");
}

/// Quitting while a Telegram read hangs (here a stalled `messages.getDialogs`) must still
/// let the worker finish its exit sequence and flush storage rather than be aborted
/// mid-drain.
#[tokio::test]
async fn shutdown_worker_lets_the_worker_flush_while_a_read_hangs() {
    use tdl_protocol::BackendConfig;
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

    let (worker_storage, task, worker_cancel, worker) = start_worker(&tmp, engine).await;
    cluster
        .faults
        .update(|f| {
            f.generic_rules.push(GenericFaultRule {
                message: String::new(),
                stall_ms: 10_000,
                ..GenericFaultRule::new("messages.getDialogs", GenericFaultAction::Stall)
            });
        })
        .await;
    worker
        .cmd_tx
        .send(UiCommand::LoadDialogs)
        .await
        .expect("send load dialogs");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_flush_on_exit(worker_storage, task, worker_cancel, worker).await;
}

#[tokio::test]
async fn shutdown_worker_handle_unblocks_worker_when_update_channel_is_full() {
    use tdl_core::{MediaDescriptor, OriginRef};
    use tdl_engine::KernelDownloadRequest;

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

    let (worker_storage, task, worker_cancel, worker) =
        start_worker(&tmp, Arc::clone(&engine)).await;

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

    assert_flush_on_exit(worker_storage, task, worker_cancel, worker).await;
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

    shutdown_worker(&worker_cancel, &mut join_handle)
        .await
        .expect("abort worker");
    assert!(worker_cancel.is_cancelled());
    assert_eq!(
        Arc::strong_count(&held),
        1,
        "stalled worker task must be aborted and dropped before shutdown_worker returns"
    );
}

#[tokio::test]
async fn shutdown_reports_an_unexpected_worker_exit() {
    let cancel = CancelToken::new();
    let mut worker = tokio::spawn(async { panic!("simulated worker failure") });
    let error = shutdown_worker(&cancel, &mut worker)
        .await
        .expect_err("panic");
    assert!(error.to_string().contains("worker"));
}
