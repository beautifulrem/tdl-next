use super::*;
use crate::common::ActiveDownload;

async fn setup_retry(
    cluster: &MockTelegramCluster,
    channel_id: i64,
    file_name: &str,
    seed: u8,
) -> (
    tempfile::TempDir,
    tdl_engine::EngineHandle,
    std::sync::Arc<tdl_protocol::GrammersBackend>,
) {
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            channel_id,
            9_876_543_210,
            "Retry",
            Some("retry"),
        ))
        .await;
    let file_id = channel_id * 10;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, seed);
    cluster.seed_file(file_id, payload).await;
    cluster
        .seed_message(MockMessageSpec::new(channel_id, 1, "first").with_file(file_id, file_name))
        .await;
    setup_engine(cluster, crate::common::single_worker()).await
}

#[tokio::test]
async fn retry_cleanup_failure_warns_but_preserves_the_download_and_allows_another_retry() {
    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend) = setup_retry(&cluster, 7510, "cleanup.bin", 90).await;
    let download = async || {
        let opts = DownloadOptions {
            dir: tmp.path().join("dl"),
            sources: vec!["https://t.me/c/7510/1".into()],
            overwrite: true,
            ..Default::default()
        };
        let mut result = engine
            .submit_download(opts, engine.cancel_token())
            .await
            .expect("download");
        assert!(result.failed.is_empty());
        result.completed.pop().expect("completed file")
    };
    let first = download().await;
    let key = format!("dl_retry:{}", first.task_id);
    let db = rusqlite::Connection::open(engine.storage().db_path()).expect("open");
    db.execute_batch(
        "CREATE TRIGGER block_cleanup BEFORE DELETE ON app_metadata
         WHEN OLD.key GLOB 'dl_retry:*' BEGIN SELECT RAISE(ABORT, 'cleanup failed'); END;",
    )
    .expect("fail only retry cleanup");

    let mut events = engine.subscribe();
    let retry = download().await;
    assert_ne!(first.task_id, retry.task_id);
    assert_eq!(
        std::fs::read(&retry.destination).expect("read"),
        MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 90)
    );
    let metadata = async || {
        engine
            .storage()
            .get_app_metadata(&key)
            .await
            .expect("read metadata")
    };
    assert_eq!(metadata().await, Some(retry.task_id.to_string()));
    let mut warned = false;
    while let Ok(event) = events.try_recv() {
        if let EngineEvent::LogNotice {
            task_id,
            level: tdl_engine::NoticeLevel::Warn,
            message,
        } = event
        {
            warned |= task_id == Some(retry.task_id) && message.contains("retry record");
        }
    }
    assert!(warned, "the failed cleanup must be visible");

    db.execute_batch("DROP TRIGGER block_cleanup")
        .expect("allow cleanup");
    let next = download().await;
    assert_ne!(next.task_id, retry.task_id);
    assert_eq!(metadata().await, None);
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn retry_after_canceled_download_resumes_paused_progress_on_continue() {
    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend) = setup_retry(&cluster, 7501, "retry.bin", 0x5A).await;
    let opts = DownloadOptions {
        dir: tmp.path().join("dl"),
        sources: vec!["https://t.me/c/7501/1".to_string()],
        ..Default::default()
    };

    // 1. Start initial download, pause after the first chunk, and cancel permanently
    //    so its deterministic TransferId becomes terminal (`Canceled`).
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;
    let det_id = ActiveDownload::start(&engine, &opts).await.pause().await;
    engine.cancel_task(det_id).await.expect("cancel det_id");
    assert_eq!(
        engine
            .get_task(det_id)
            .await
            .expect("get")
            .expect("row")
            .state,
        TransferState::Canceled
    );

    // 2. Retry after terminal `Canceled` gets a fresh task_id, downloads >= 1 chunk, then pauses.
    let retry_id = ActiveDownload::start(&engine, &opts).await.pause().await;
    assert_ne!(retry_id, det_id);
    let paused_retry = engine
        .get_task(retry_id)
        .await
        .expect("get retry")
        .expect("retry row");
    assert_eq!(paused_retry.state, TransferState::Paused);
    assert!(paused_retry.bitmap.completed_bytes() > 0);

    // 3. Re-run submit_download without --restart: must reuse `retry_id` and resume its `.part`.
    cluster.faults.update(|f| f.chunk_delay = None).await;
    let done = engine
        .submit_download(opts, engine.cancel_token())
        .await
        .expect("resumed retry must complete");
    assert_eq!(done.completed.len(), 1);
    assert_eq!(done.completed[0].task_id, retry_id);
    assert!(
        done.completed[0].resumed_bytes > 0,
        "expected resumed_bytes > 0, got {}",
        done.completed[0].resumed_bytes
    );
    assert_eq!(
        std::fs::read(&done.completed[0].destination).expect("read"),
        MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x5A)
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn retry_after_terminal_download_does_not_hijack_other_messages_paused_task_at_same_path() {
    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend) = setup_retry(&cluster, 7502, "shared.bin", 0x3A).await;
    let payload_b = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x7B);
    cluster.seed_file(75_021, payload_b).await;
    cluster
        .seed_message(MockMessageSpec::new(7502, 2, "second").with_file(75_021, "shared.bin"))
        .await;
    let dl_dir = tmp.path().join("dl");

    // 1. Download Message A under `{{ .FileName }}`, pause mid-way, and cancel terminally.
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;
    let opts_a = DownloadOptions {
        dir: dl_dir.clone(),
        template: "{{ .FileName }}".to_string(),
        sources: vec!["https://t.me/c/7502/1".to_string()],
        ..Default::default()
    };
    let det_a = ActiveDownload::start(&engine, &opts_a).await.pause().await;
    engine.cancel_task(det_a).await.expect("cancel det_a");

    // 2. Start Message B rendering to the exact same path `shared.bin`, pause mid-way.
    let opts_b = DownloadOptions {
        sources: vec!["https://t.me/c/7502/2".to_string()],
        ..opts_a.clone()
    };
    let det_b = ActiveDownload::start(&engine, &opts_b).await.pause().await;
    assert_ne!(det_b, det_a);
    let paused_b_before = engine.get_task(det_b).await.expect("get b").expect("row b");
    assert_eq!(paused_b_before.state, TransferState::Paused);
    let b_done_before = paused_b_before.bitmap.completed_bytes();
    assert!(b_done_before > 0);

    // 3. Retry Message A (whose `det_a` is terminal Canceled): must NOT hijack `det_b`!
    cluster.faults.update(|f| f.chunk_delay = None).await;
    let done_a = engine
        .submit_download(opts_a, engine.cancel_token())
        .await
        .expect("retry A must complete");
    assert_eq!(done_a.completed.len(), 1);
    assert_ne!(
        done_a.completed[0].task_id, det_b,
        "retrying terminal Message A must never hijack Message B's paused task"
    );
    assert_eq!(
        std::fs::read(&done_a.completed[0].destination).expect("read a"),
        MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x3A)
    );

    let paused_b_after = engine
        .get_task(det_b)
        .await
        .expect("get b after")
        .expect("row b after");
    assert_eq!(paused_b_after.state, TransferState::Paused);
    assert_eq!(paused_b_after.bitmap.completed_bytes(), b_done_before);
    assert_eq!(paused_b_after.media, paused_b_before.media);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn restart_blocks_active_retry_and_cancels_paused_retry_so_part_cleans_up() {
    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend) = setup_retry(&cluster, 7503, "clean.bin", 0x6C).await;
    let base_opts = DownloadOptions {
        dir: tmp.path().join("dl"),
        sources: vec!["https://t.me/c/7503/1".to_string()],
        ..Default::default()
    };

    // 1. Make det_id terminal (`Canceled`).
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;
    let det_id = ActiveDownload::start(&engine, &base_opts)
        .await
        .pause()
        .await;
    engine.cancel_task(det_id).await.expect("cancel det_id");

    // 2. Start tracked retry `retry_id`; while it is active, a concurrent `--restart` must fail
    //    without clearing `dl_retry:{det_id}`.
    let retry = ActiveDownload::start(&engine, &base_opts).await;
    let retry_id = retry.id;
    assert_ne!(retry_id, det_id);
    let restart_opts = DownloadOptions {
        restart: true,
        ..base_opts.clone()
    };
    let race_err = engine
        .submit_download(restart_opts.clone(), engine.cancel_token())
        .await
        .expect_err("concurrent --restart while retry is active must fail");
    assert!(
        matches!(race_err, EngineError::InvalidInput(_)),
        "expected InvalidInput, got {race_err:?}"
    );
    assert_eq!(
        engine
            .storage()
            .get_app_metadata(&format!("dl_retry:{det_id}"))
            .await
            .expect("meta"),
        Some(retry_id.to_string()),
        "failed concurrent --restart must preserve dl_retry metadata"
    );

    // Pause retry_id.
    retry.pause().await;
    let part_path = engine
        .get_task(retry_id)
        .await
        .expect("get retry")
        .expect("retry row")
        .staging_path
        .expect("staging_path");
    assert!(part_path.exists());

    // 3. Now run `--restart`: must cancel superseded paused `retry_id` cleanly so canceling
    //    the restarted `det_id` removes `.part` from disk instead of leaving a zombie blocker.
    let restarted = ActiveDownload::start(&engine, &restart_opts).await;
    assert_eq!(restarted.id, det_id);
    assert_eq!(
        engine
            .get_task(retry_id)
            .await
            .expect("get retry after restart")
            .expect("retry row")
            .state,
        TransferState::Canceled,
        "superseded paused retry must be canceled on --restart"
    );
    restarted.pause().await;
    engine
        .cancel_task(det_id)
        .await
        .expect("cancel restarted det_id");
    assert!(
        !part_path.exists(),
        ".part must be removed once restarted det_id is canceled (no zombie paused retry blocker)"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn restart_without_overwrite_preserves_paused_retry_and_rejects_active_retry_without_mutation()
 {
    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend) = setup_retry(&cluster, 9201, "keep_retry.bin", 0xC3).await;
    let dl_dir = tmp.path().join("dl_restart_guard");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");

    let base_opts = DownloadOptions {
        dir: dl_dir.clone(),
        sources: vec!["https://t.me/c/9201/1".to_string()],
        overwrite: true,
        ..Default::default()
    };

    // 1. Complete initial download so `det_id` is Completed and destination file exists on disk.
    let done = engine
        .submit_download(base_opts.clone(), engine.cancel_token())
        .await
        .expect("initial download");
    assert_eq!(done.completed.len(), 1);
    let det_id = done.completed[0].task_id;
    let dest_path = done.completed[0].destination.clone();
    assert!(dest_path.exists());

    // 2. Start tracked retry and pause it so `retry_id` is Paused with a live `.part`.
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(80)))
        .await;
    let retry_id = ActiveDownload::start(&engine, &base_opts)
        .await
        .pause()
        .await;
    assert_ne!(retry_id, det_id);
    let retry_row = engine
        .get_task(retry_id)
        .await
        .expect("get retry")
        .expect("retry row");
    assert_eq!(retry_row.state, TransferState::Paused);
    let part_path = retry_row.staging_path.clone().expect("staging_path");
    assert!(part_path.exists());

    // 3. `--restart` WITHOUT `--overwrite` when destination exists must fail BEFORE canceling
    //    the paused retry, deleting its `.part`, or clearing `dl_retry:{det_id}`.
    let restart_no_overwrite = DownloadOptions {
        restart: true,
        overwrite: false,
        ..base_opts.clone()
    };
    let err = engine
        .submit_download(restart_no_overwrite, engine.cancel_token())
        .await
        .expect_err("--restart without --overwrite must fail when destination exists");
    assert!(
        matches!(err, EngineError::InvalidInput(ref m) if m.contains("already exists")),
        "expected already-exists InvalidInput, got {err:?}"
    );
    assert_eq!(
        engine
            .get_task(retry_id)
            .await
            .expect("get retry after rejected restart")
            .expect("retry row")
            .state,
        TransferState::Paused,
        "rejected --restart without --overwrite must not cancel paused retry"
    );
    assert!(
        part_path.exists(),
        "rejected --restart without --overwrite must preserve paused retry .part"
    );
    assert_eq!(
        engine
            .storage()
            .get_app_metadata(&format!("dl_retry:{det_id}"))
            .await
            .expect("meta"),
        Some(retry_id.to_string()),
        "rejected --restart without --overwrite must preserve dl_retry metadata"
    );

    // 4. Mark `retry_id` persisted `Running` (simulating another live process) with mismatched
    //    destination so both `--restart` and non-restart retry replacement must fail closed
    //    without canceling `retry_id` or unlinking its `.part`.
    let mut active_retry = retry_row;
    active_retry.state = TransferState::Running;
    active_retry.destination = Some(dl_dir.join("other_name.bin"));
    engine
        .storage()
        .upsert_task(&active_retry)
        .await
        .expect("seed active retry");

    for restart in [true, false] {
        let opts = DownloadOptions {
            restart,
            overwrite: true,
            ..base_opts.clone()
        };
        let err = engine
            .submit_download(opts, engine.cancel_token())
            .await
            .expect_err("persisted active tracked retry must reject restart/replacement");
        assert!(
            matches!(err, EngineError::InvalidInput(ref m) if m.contains("already has an active transfer")),
            "restart={restart}: expected active-transfer InvalidInput, got {err:?}"
        );
        assert_eq!(
            engine
                .get_task(retry_id)
                .await
                .expect("get active retry")
                .expect("row")
                .state,
            TransferState::Running,
            "restart={restart}: active tracked retry must not be mutated"
        );
        assert!(
            part_path.exists(),
            "restart={restart}: active tracked retry .part must not be unlinked"
        );
        assert_eq!(
            engine
                .storage()
                .get_app_metadata(&format!("dl_retry:{det_id}"))
                .await
                .expect("meta"),
            Some(retry_id.to_string()),
            "restart={restart}: dl_retry metadata must not be overwritten or deleted"
        );
    }

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
