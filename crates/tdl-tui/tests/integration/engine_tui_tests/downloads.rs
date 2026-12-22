use super::*;

/// Seeds a channel with one media file, spawns a worker, loads dialogs + media,
/// and starts the download. Returns the pieces tests need to drive or observe it.
async fn start_media_download(
    cluster: &MockTelegramCluster,
    file_id: i64,
    payload: Vec<u8>,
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
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            555,
            "Test Channel 测试频道",
            Some("testchannel"),
        ))
        .await;
    cluster.seed_file(file_id, payload).await;
    cluster
        .seed_message(MockMessageSpec::new(2001, 1, "sample").with_file(file_id, file_name))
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

    worker
        .cmd_tx
        .send(UiCommand::LoadDialogs)
        .await
        .expect("send");
    wait_for_app(&mut app, &mut worker, |app| !app.chats.dialogs.is_empty()).await;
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
    wait_for_app(&mut app, &mut worker, |app| app.chats.dialogs[0].loaded).await;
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
        start_media_download(&cluster, 9001, payload.clone(), "中文媒體_テスト.bin", None).await;
    let dl_dir = tmp.path().join("downloads");
    let peer = PeerRefData {
        id: 2001,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };

    let expected_path = dl_dir.join("中文媒體_テスト.bin");
    wait_for_app(&mut app, &mut worker, |_| expected_path.exists()).await;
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

    wait_for_app(&mut app, &mut worker, |_| resume_dest.exists()).await;
    assert_eq!(std::fs::read(resume_dest).expect("resumed file"), payload);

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
    worker.join_handle.await.expect("worker");
}

struct StalledDownload {
    _tmp: tempfile::TempDir,
    engine: Arc<EngineHandle>,
    worker: tdl_tui::WorkerHandle,
    app: TuiApp,
    cancel: CancelToken,
}

impl StalledDownload {
    async fn start(cluster: &MockTelegramCluster, file_id: i64, name: &str, seed: u8) -> Self {
        let (tmp, engine, _, worker, app, cancel) = start_media_download(
            cluster,
            file_id,
            MockTelegramCluster::deterministic_bytes(4 * 1024 * 1024, seed),
            name,
            Some(Duration::from_millis(300)),
        )
        .await;
        Self {
            _tmp: tmp,
            engine,
            worker,
            app,
            cancel,
        }
    }

    /// The fixture starts just one task. Check its persisted state between
    /// updates so a busy worker cannot keep the test from observing a transition.
    async fn wait_for_state(&mut self, want: TransferState) -> TransferTask {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let mut tasks = self
                    .engine
                    .storage()
                    .list_tasks(None, None)
                    .await
                    .expect("list tasks");
                assert!(tasks.len() <= 1, "unexpected tasks: {tasks:?}");
                if let Some(task) = tasks.pop()
                    && task.state == want
                {
                    return task;
                }
                if let Ok(update) =
                    tokio::time::timeout(Duration::from_millis(30), self.worker.update_rx.recv())
                        .await
                {
                    self.app
                        .apply_worker_update(update.expect("worker stopped"));
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("download never reached {want:?}"))
    }

    async fn running_part(&mut self) -> (tdl_core::TransferId, PathBuf) {
        let task = self.wait_for_state(TransferState::Running).await;
        let part = task.staging_path.expect("staging path");
        wait_for_app(&mut self.app, &mut self.worker, |_| part.exists()).await;
        (task.id, part)
    }

    async fn cancel_and_check(&mut self, id: tdl_core::TransferId, part: &std::path::Path) {
        self.worker
            .cmd_tx
            .send(UiCommand::CancelTask(id))
            .await
            .expect("send cancel");
        assert_eq!(self.wait_for_state(TransferState::Canceled).await.id, id);
        wait_for_part_removal(part).await;
        self.stop().await;
    }

    async fn stop(&mut self) {
        self.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(10), &mut self.worker.join_handle)
            .await
            .expect("worker must exit within bounded time")
            .expect("worker panicked");
    }
}

// A cancellation commits its terminal row before the runner checks path
// ownership and removes the staging file. A quiet UI is not a cleanup fence.
pub(super) async fn wait_for_part_removal(part: &std::path::Path) {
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
    let mut dl = StalledDownload::start(&cluster, 9004, "doomed.bin", 0xCF).await;
    let (id, part) = dl.running_part().await;
    dl.cancel_and_check(id, &part).await;
}

#[cfg(unix)]
#[tokio::test]
async fn published_download_warns_when_sync_is_pending() {
    use std::os::unix::fs::{FileExt as _, PermissionsExt as _};

    let cluster = MockTelegramCluster::start().await;
    for resume in [false, true] {
        let mut dl = StalledDownload::start(&cluster, 9010, "sync.bin", 0xCF).await;
        let (id, part) = dl.running_part().await;
        if resume {
            let tx = dl.worker.cmd_tx.clone();
            tx.send(UiCommand::PauseTask(id)).await.expect("pause");
            let paused = dl.wait_for_state(TransferState::Paused).await;
            tx.send(UiCommand::ResumeTask(id)).await.expect("resume");
            // The part already exists. Wait for the resumed writer to reopen it.
            wait_for_app(&mut dl.app, &mut dl.worker, |app| {
                app.filtered_active_transfers()
                    .iter()
                    .any(|s| s.task_id == id && s.bytes_done > paused.bitmap.completed_bytes())
            })
            .await;
        }
        let dir = part.parent().expect("download directory");
        let permissions = dir.metadata().expect("directory").permissions();
        let staged = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&part)
            .expect("open part");
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o300)).expect("deny sync");
        let can_sync = std::fs::File::open(dir).is_ok();
        if can_sync {
            eprintln!(
                "Skipping pending sync assertions because this user can read a 0300 directory"
            );
        } else {
            // Corrupt an already written range to interrupt file-only verification.
            wait_for_app(&mut dl.app, &mut dl.worker, |_| {
                let mut byte = [0];
                staged.read_exact_at(&mut byte, 0).is_ok() && byte[0] == 0xCF
            })
            .await;
            staged.write_all_at(&[0], 0).expect("change first byte");
            wait_for_app(&mut dl.app, &mut dl.worker, |app| {
                app.status
                    .as_ref()
                    .is_some_and(|s| s.is_error && s.message.contains("sync pending"))
            })
            .await;
            assert!(dir.join("sync.bin").is_file());
            assert_eq!(dl.wait_for_state(TransferState::Paused).await.id, id);
            staged.write_all_at(&[0xCF], 0).expect("repair first byte");
        }
        std::fs::set_permissions(dir, permissions).expect("restore permissions");
        if !can_sync {
            cluster.clear_audit_log().await;
            let path = dir.join("sync.bin");
            if resume {
                // A file of the same length must still pass the stored chunk checks.
                let mut bytes = std::fs::read(&path).expect("saved download");
                bytes[2 * 1024 * 1024] ^= 1;
                std::fs::write(&path, &bytes).expect("change middle chunk");
                dl.worker
                    .cmd_tx
                    .send(UiCommand::ResumeTask(id))
                    .await
                    .expect("resume");
                wait_for_app(&mut dl.app, &mut dl.worker, |app| {
                    app.status
                        .as_ref()
                        .is_some_and(|s| s.message.contains("overwrite is disabled"))
                })
                .await;
                assert_eq!(std::fs::read(&path).expect("preserved file"), bytes);
                bytes[2 * 1024 * 1024] ^= 1;
                std::fs::write(&path, bytes).expect("repair file");
            }
            dl.worker
                .cmd_tx
                .send(UiCommand::ResumeTask(id))
                .await
                .expect("retry publication");
            wait_for_app(&mut dl.app, &mut dl.worker, |app| {
                app.status
                    .as_ref()
                    .is_some_and(|s| s.message.starts_with("Downloaded "))
            })
            .await;
            let snapshot = dl.engine.snapshot().await;
            assert!(
                snapshot
                    .tasks
                    .iter()
                    .any(|task| { task.task_id == id && task.state == TransferState::Completed })
            );
            assert_eq!(dl.wait_for_state(TransferState::Completed).await.id, id);
            assert!(
                cluster
                    .audit_log()
                    .await
                    .iter()
                    .all(|entry| entry.rpc_name != "upload.getFile")
            );
        }
        dl.stop().await;
    }
}

#[tokio::test]
async fn pausing_a_running_download_reports_paused_not_failed() {
    let cluster = MockTelegramCluster::start().await;
    let mut dl = StalledDownload::start(&cluster, 9003, "slow.bin", 0xCE).await;
    let (id, part) = dl.running_part().await;
    dl.worker
        .cmd_tx
        .send(UiCommand::PauseTask(id))
        .await
        .expect("send pause");
    assert_eq!(dl.wait_for_state(TransferState::Paused).await.id, id);
    // Include late reports from the interrupted download when checking the final banner.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    while let Ok(Some(update)) = tokio::time::timeout_at(deadline, dl.worker.update_rx.recv()).await
    {
        dl.app.apply_worker_update(update);
    }
    let banner = dl.app.status.as_ref().expect("status banner");
    assert!(
        !banner.is_error && banner.message == "Paused 'slow.bin'",
        "pause must not be reported as a failure: {banner:?}"
    );
    assert!(part.exists(), "pause must keep the .part for resume");

    // Canceling the paused task discards its staging file.
    dl.cancel_and_check(id, &part).await;
}

#[tokio::test]
async fn worker_exit_during_stalled_download_persists_paused_not_running() {
    let cluster = MockTelegramCluster::start().await;
    let mut dl = StalledDownload::start(&cluster, 9002, "big.bin", 0xCD).await;
    let id = dl.wait_for_state(TransferState::Running).await.id;
    dl.stop().await;

    let task = dl
        .engine
        .storage()
        .get_task(id)
        .await
        .expect("get task")
        .expect("task row");
    assert_eq!(task.state, TransferState::Paused);
}
