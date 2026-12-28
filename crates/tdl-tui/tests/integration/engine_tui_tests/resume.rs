use super::*;
use tdl_core::TransferId;
use tdl_tui::WorkerHandle;

async fn assert_resume_rejected(worker: &mut WorkerHandle, id: TransferId, expected: &str) {
    worker
        .cmd_tx
        .send(UiCommand::ResumeTask(id))
        .await
        .expect("resume");
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(update) = worker.update_rx.recv().await {
            if let WorkerUpdate::StatusBanner {
                is_error: true,
                message,
                ..
            } = update
            {
                assert!(
                    message.contains(expected),
                    "unexpected resume error: {message}"
                );
                return;
            }
        }
        panic!("worker closed before resume rejection");
    })
    .await
    .expect("missing rejection banner");
}

// A Paused row alone cannot distinguish an untouched task from a completed
// Resume -> Pause pair. Wait for the acknowledgement and drain late errors.
async fn assert_settled(
    worker: &mut WorkerHandle,
    storage: &StorageHandle,
    id: TransferId,
    expected: TransferState,
    banner: Option<&str>,
) {
    let mut acknowledged = banner.is_none();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match tokio::time::timeout(Duration::from_millis(120), worker.update_rx.recv()).await {
                Ok(Some(WorkerUpdate::StatusBanner {
                    is_error, message, ..
                })) => {
                    assert!(
                        !is_error,
                        "unexpected error while waiting for {expected:?}: {message}"
                    );
                    acknowledged |= banner.is_some_and(|prefix| message.starts_with(prefix));
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("worker closed before {expected:?}"),
                Err(_) if acknowledged => {
                    let task = storage.get_task(id).await.expect("get").expect("task");
                    if task.state == expected {
                        return;
                    }
                }
                Err(_) => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("task {id} did not settle to {expected:?}, expected {banner:?}"));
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
        assert_resume_rejected(&mut worker, task.id, "isn't supported").await;
        let after = storage.get_task(task.id).await.expect("get").expect("task");
        assert_eq!(after.state, TransferState::Paused);
    }

    cancel.cancel();
    worker.join_handle.await.expect("worker shutdown");
}

fn paused_download(
    dir: &std::path::Path,
    name: &str,
    location: tdl_protocol::FileLocation,
    size: u64,
) -> (TransferTask, PathBuf, PathBuf) {
    let mut task = TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        size,
        1_700_000_020,
    );
    let paths = tdl_engine::resolve_download_paths(dir, std::path::Path::new(name), task.id, false)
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
        size: Some(size),
        location,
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

    let seed_paused =
        |name: &str| paused_download(tmp.path(), name, loc.clone(), payload.len() as u64);

    // 0) Resume of a paused download whose destination is occupied must surface the conflict
    //    and leave the task Paused with its .part untouched (never stuck Queued).
    let (blocked, dest, part) = seed_paused("occupied.bin");
    storage.upsert_task(&blocked).await.expect("seed");
    std::fs::write(&dest, b"existing").expect("occupy");
    assert_resume_rejected(&mut worker, blocked.id, "already exists").await;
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
    assert_eq!(std::fs::read(part).expect("staging"), b"partial");

    // 1) Duplicate ResumeTask back-to-back must complete cleanly with zero error banners.
    let (dup_task, dup_dest, _) = seed_paused("dup-resume.bin");
    storage.upsert_task(&dup_task).await.expect("seed dup");
    for _ in 0..2 {
        worker
            .cmd_tx
            .send(UiCommand::ResumeTask(dup_task.id))
            .await
            .expect("resume");
    }
    assert_settled(
        &mut worker,
        &storage,
        dup_task.id,
        TransferState::Completed,
        None,
    )
    .await;
    assert_eq!(std::fs::read(&dup_dest).expect("read dup"), payload);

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
    assert_settled(
        &mut worker,
        &storage,
        pause_task.id,
        TransferState::Paused,
        Some("Paused "),
    )
    .await;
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
    assert_settled(
        &mut worker,
        &storage,
        cancel_task.id,
        TransferState::Canceled,
        Some("Canceled "),
    )
    .await;
    super::downloads::wait_for_part_removal(&cancel_part).await;
    assert_eq!(
        std::fs::read(unrelated).expect("keep other file"),
        b"unrelated"
    );

    cancel.cancel();
    worker.join_handle.await.expect("worker shutdown");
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
        .seed_message(MockMessageSpec::new(2001, 51, "png").with_file(9103, "file.bin"))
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
    assert_resume_rejected(&mut worker, task.id, "already exists").await;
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
    assert_settled(
        &mut worker,
        &storage,
        task.id,
        TransferState::Completed,
        None,
    )
    .await;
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
    worker.join_handle.await.expect("worker shutdown");
    (*engine).clone().shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn adding_an_account_or_clearing_a_profile_preserves_a_running_download() {
    let cluster = MockTelegramCluster::start().await;
    let payload = vec![0x31; 64 * 1024];
    let loc = cluster.seed_file(9201, payload.clone()).await;
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_secs(1)))
        .await;
    let (tmp, engine, backend, storage) = setup_test_engine_with_backend(Some(&cluster)).await;
    let namespace = Namespace::default();
    let (task, dest, _) = paused_download(tmp.path(), "continue.bin", loc, payload.len() as u64);
    storage.upsert_task(&task).await.expect("seed");
    let revision = storage
        .session_revision(&namespace)
        .await
        .expect("revision");
    let cancel = CancelToken::new();
    let mut worker = spawn_worker(
        engine,
        storage.clone(),
        TuiConfig {
            download_dir: tmp.path().to_path_buf(),
            ..TuiConfig::default()
        },
        cancel.clone(),
    );
    worker
        .cmd_tx
        .send(UiCommand::ResumeTask(task.id))
        .await
        .expect("resume");
    let target = Namespace::new("another").expect("namespace");
    worker
        .cmd_tx
        .send(UiCommand::OpenForSignIn(target.clone()))
        .await
        .expect("add account");
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut running = false;
        let mut refused = false;
        while !running || !refused {
            match worker.update_rx.recv().await.expect("update") {
                WorkerUpdate::EngineEvent(ev)
                    if matches!(*ev, EngineEvent::TaskStateChanged { task_id, to: TransferState::Running, .. } if task_id == task.id) => running = true,
                WorkerUpdate::NamespaceSwitchFailed { active_namespace, requested, message } => {
                    assert_eq!(active_namespace, namespace);
                    assert_eq!(requested, target);
                    assert!(message.contains("pause"));
                    refused = true;
                }
                WorkerUpdate::SessionOpened { .. } => panic!("account switch interrupted download"),
                _ => {}
            }
        }
        worker.cmd_tx.send(UiCommand::ClearProfile { namespace, revision, req_id: 12 }).await.expect("cleanup");
        loop {
            match worker.update_rx.recv().await.expect("worker") {
                WorkerUpdate::SessionReopenRequired { .. } => panic!("transfer lock refusal invalidated the session"),
                WorkerUpdate::LogoutFailed { message, .. } => {
                    assert!(message.contains("active transfer"), "{message}");
                    break;
                }
                WorkerUpdate::ProfileCleared { .. } | WorkerUpdate::LoggedOut(_) => panic!("purged an active account"),
                _ => {}
            }
        }
    }).await.expect("reject cleanup during transfer");
    assert_settled(
        &mut worker,
        &storage,
        task.id,
        TransferState::Completed,
        None,
    )
    .await;
    assert_eq!(std::fs::read(dest).expect("download"), payload);
    cancel.cancel();
    worker.join_handle.await.expect("worker exit");
    backend.shutdown().await;
}
