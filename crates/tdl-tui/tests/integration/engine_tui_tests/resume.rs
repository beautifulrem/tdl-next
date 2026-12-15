use super::*;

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
