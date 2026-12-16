use super::*;

/// Redirects the first request on DC 1 to DC 4 with `FILE_MIGRATE_4`, then serves `bytes` from
/// DC 4 once `release` is notified.
struct MigrateOnceHook {
    bytes: Vec<u8>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl InMemHooks for MigrateOnceHook {
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        if location.dc_id() != 4 {
            return Some(Err(ProtocolError::FileMigrate { dc_id: 4 }));
        }
        self.release.notified().await;
        self.release.notify_one();
        Some(Ok(payload_chunk(&self.bytes, offset, limit, 0)))
    }
}

#[tokio::test]
async fn file_migrate_persists_the_new_dc_without_touching_the_state() {
    let payload = MockTelegramCluster::deterministic_bytes(8_192, 0x2D);
    let release = Arc::new(tokio::sync::Notify::new());
    let (tmp, engine) = setup_hooked_engine(MigrateOnceHook {
        bytes: payload.clone(),
        release: Arc::clone(&release),
    })
    .await;
    let task_id = tdl_core::TransferId::new();
    let req = KernelDownloadRequest {
        task_id: Some(task_id),
        ..download_request(
            tmp.path().join("out"),
            dummy_media(Some(payload.len() as u64), "migrated.bin"),
        )
    };
    let eng = engine.clone();
    let download = tokio::spawn(async move { eng.run_download(req, eng.cancel_token()).await });

    // The worker is parked on DC 4, after persisting the migration.
    let migrated = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(Some(task)) = engine.get_task(task_id).await
                && task.media.as_ref().is_some_and(|m| m.location.dc_id() == 4)
            {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the migrated location is persisted");
    assert_eq!(migrated.state, TransferState::Running);
    assert_eq!(migrated.attempt, 1);
    assert_eq!(
        migrated.media.as_ref().and_then(|m| m.size),
        Some(payload.len() as u64)
    );

    release.notify_one();
    let res = download
        .await
        .expect("join")
        .expect("download completes on DC 4");
    assert_eq!(
        Sha256::digest(std::fs::read(&res.destination).expect("read")),
        Sha256::digest(&payload)
    );
    let done = engine.get_task(task_id).await.expect("get").expect("task");
    assert_eq!(done.state, TransferState::Completed);
    assert_eq!(done.media.as_ref().map(|m| m.location.dc_id()), Some(4));

    engine.shutdown().await.expect("shutdown");
}

/// Awaits `op` on the runtime, canceling `cancel` and failing if it has not finished in time.
async fn finish_or_cancel<T: Send + 'static>(
    what: &str,
    cancel: &CancelToken,
    op: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    let handle = tokio::spawn(op);
    match tokio::time::timeout(Duration::from_secs(10), handle).await {
        Ok(joined) => joined.expect("join"),
        Err(_) => {
            cancel.cancel();
            panic!("{what} kept following FILE_MIGRATE instead of failing");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endless_file_migrate_fails_instead_of_looping() {
    let (tmp, engine) = setup_fault_engine(ChunkFaultMode::Migrate { dc_id: 1 }).await;
    let out_dir = tmp.path().join("out");

    for (name, size) in [("known.bin", Some(8_192)), ("stream.bin", None)] {
        let cancel = engine.cancel_token();
        let eng = engine.clone();
        let req = download_request(out_dir.clone(), dummy_media(size, name));
        let op_cancel = cancel.clone();
        let res = finish_or_cancel(name, &cancel, async move {
            eng.run_download(req, op_cancel).await
        })
        .await;
        assert!(
            matches!(res, Err(EngineError::Protocol(ref msg)) if msg.contains("FILE_MIGRATE")),
            "{name}: got {res:?}"
        );
    }

    let entry = crate::common::serve_entry(2001, 1, dummy_media(Some(8_192), "serve.bin"));
    let reader = engine.open_serve_reader_with_options(entry, None);
    let cancel = engine.cancel_token();
    let op_cancel = cancel.clone();
    let res = finish_or_cancel("serve reader", &cancel, async move {
        reader.read_range(0, 4_096, &op_cancel).await
    })
    .await;
    assert!(
        matches!(res, Err(EngineError::Protocol(ref msg)) if msg.contains("FILE_MIGRATE")),
        "serve: got {res:?}"
    );

    engine.shutdown().await.expect("shutdown");
}

struct StreamMigrateHook {
    payload: Vec<u8>,
}

#[async_trait]
impl InMemHooks for StreamMigrateHook {
    async fn on_get_file_chunk(
        &self,
        lease: &LaneLease,
        _location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        if lease.dc_id == 1 {
            return Some(Err(ProtocolError::FileMigrate { dc_id: 2 }));
        }
        Some(Ok(payload_chunk(
            &self.payload,
            offset,
            limit,
            1_700_000_888,
        )))
    }
}

#[tokio::test]
async fn stream_file_migrate_persists_migrated_dc_in_storage() {
    let payload: Vec<u8> = (0..5_000usize).map(|i| ((i * 17) % 251) as u8).collect();
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        threads: 2,
        part_size: 4096,
        ..AppConfig::default()
    };
    let hook = Arc::new(StreamMigrateHook {
        payload: payload.clone(),
    });
    let backend = Arc::new(InMemBackend::with_hooks(1, hook));
    let engine = open_engine(
        &data_dir,
        EngineConfig::from_app_config(app).expect("cfg"),
        &backend,
    )
    .await;

    let res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: dummy_media(None, "migrated.bin"),
                base_dir: tmp.path().to_path_buf(),
                relative_path: std::path::PathBuf::from("migrated.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: false,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("stream download must follow FILE_MIGRATE");
    assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
    let stored = engine
        .storage()
        .get_task(res.task_id)
        .await
        .expect("get_task")
        .expect("task present");
    assert_eq!(
        stored.media.as_ref().map(|m| m.location.dc_id()),
        Some(2),
        "stream FILE_MIGRATE must persist migrated DC 2 in SQLite"
    );
    engine.shutdown().await.expect("shutdown");
}
