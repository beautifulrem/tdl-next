use super::*;

#[tokio::test]
async fn failed_bitmap_reset_rolls_back_the_interrupted_task_and_its_history() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    task.state = TransferState::Running;
    let part = tmp.path().join("file.part");
    task.staging_path = Some(part.clone());
    task.destination = Some(tmp.path().join("file.bin"));
    storage.upsert_task(&task).await.expect("seed");
    storage
        .mark_chunk_done(task.id, 8192, 0, 4096, Some(123), 110)
        .await
        .expect("mark");
    storage.flush().await.expect("flush");
    let before = storage.get_task(task.id).await.expect("task");
    let progress = storage
        .get_bitmap_with_crc(task.id)
        .await
        .expect("progress");
    let db = rusqlite::Connection::open(storage.db_path()).expect("second writer");
    db.execute_batch(
        "CREATE TRIGGER reject_reset BEFORE UPDATE ON chunk_bitmaps
        BEGIN SELECT RAISE(ABORT, 'reset rejected'); END;",
    )
    .expect("inject failure");

    // Missing staging should pause. A directory at the same path should fail the task.
    for unsafe_path in [false, true] {
        if unsafe_path {
            fs::create_dir(&part).expect("directory at staging path");
        }
        let err = storage
            .reconcile_on_startup(200)
            .await
            .expect_err("rejected reset");
        assert!(err.to_string().contains("reset rejected"), "{err}");
        assert_eq!(storage.get_task(task.id).await.expect("task"), before);
        assert_eq!(
            storage
                .get_bitmap_with_crc(task.id)
                .await
                .expect("progress"),
            progress
        );
        assert!(history_states(storage.db_path(), task.id).is_empty());
    }
    db.execute_batch("DROP TRIGGER reject_reset")
        .expect("allow reset");
    let report = storage.reconcile_on_startup(300).await.expect("retry");
    assert_eq!(report.failed_unsafe_paths, [task.id]);
    assert_eq!(history_states(storage.db_path(), task.id), ["failed"]);
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn reconcile_handles_missing_corrupt_finalized_and_symlink_part_files() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("reconcile_cases");
    let storage = StorageHandle::open_in_dir(&data_dir).await.expect("open");
    let ns = Namespace::default();

    // Case 1: Missing .part resets bitmap
    let mut t_missing = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_missing.staging_path = Some(tmp.path().join("missing.part"));
    t_missing.destination = Some(tmp.path().join("missing.bin"));
    storage.upsert_task(&t_missing).await.expect("upsert");
    storage
        .mark_chunk_done(t_missing.id, 8192, 0, 4096, None, 110)
        .await
        .expect("mark");

    // Case 2: Corrupted header / truncated .part resets bitmap
    let corrupt_part = tmp.path().join("corrupt.part");
    let orig = fill_deterministic(0, 8192);
    write_part_range(&corrupt_part, 0, &orig);
    let mut t_corrupt = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_corrupt.staging_path = Some(corrupt_part.clone());
    t_corrupt.destination = Some(tmp.path().join("corrupt.bin"));
    storage
        .upsert_task_with_crc(&t_corrupt, Some(compute_part_header_crc32(&orig)))
        .await
        .expect("upsert");
    storage
        .mark_chunk_done(t_corrupt.id, 8192, 0, 4096, None, 110)
        .await
        .expect("mark");
    // Overwrite .part with corrupted header bytes (even shorter than 4096)
    fs::write(&corrupt_part, b"CORRUPTED_PART_HEADER").expect("corrupt part");

    // Case 3: Header CRC mismatch with matching size also resets bitmap
    let crc_mismatch_part = tmp.path().join("crc_mismatch.part");
    write_part_range(&crc_mismatch_part, 0, &orig);
    let mut t_crc = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_crc.staging_path = Some(crc_mismatch_part.clone());
    t_crc.destination = Some(tmp.path().join("crc_mismatch.bin"));
    storage
        .upsert_task_with_crc(&t_crc, Some(compute_part_header_crc32(&orig)))
        .await
        .expect("upsert");
    storage
        .mark_chunk_done(t_crc.id, 8192, 0, 4096, None, 110)
        .await
        .expect("mark");
    let mut tampered = orig.clone();
    tampered[123] ^= 0xAA;
    write_part_range(&crc_mismatch_part, 0, &tampered);

    // Case 4: Already-finalized destination transitions cleanly to Completed
    let fin_dest = tmp.path().join("finalized.bin");
    fs::write(&fin_dest, &orig).expect("write dest");
    let mut t_fin = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_fin.staging_path = Some(tmp.path().join("finalized.bin.part")); // does not exist
    t_fin.destination = Some(fin_dest);
    storage.upsert_task(&t_fin).await.expect("upsert");
    storage
        .mark_chunk_done(t_fin.id, 8192, 0, 8192, None, 110)
        .await
        .expect("mark complete");

    // Case 5 (Unix): Symlink .part fails task without touching target
    #[cfg(unix)]
    let (t_sym_id, outside_target) = {
        let outside = tmp.path().join("outside_secret.txt");
        fs::write(&outside, b"DO_NOT_MODIFY").expect("write outside");
        let sym_part = tmp.path().join("evil.part");
        std::os::unix::fs::symlink(&outside, &sym_part).expect("symlink");
        let mut t_sym = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
        t_sym.staging_path = Some(sym_part);
        t_sym.destination = Some(tmp.path().join("evil.bin"));
        storage.upsert_task(&t_sym).await.expect("upsert");
        (t_sym.id, outside)
    };

    let rep = storage.reconcile_on_startup(500).await.expect("reconcile");
    assert!(rep.bitmaps_reset.contains(&t_missing.id));
    assert!(rep.bitmaps_reset.contains(&t_corrupt.id));
    assert!(rep.bitmaps_reset.contains(&t_crc.id));
    assert!(rep.finalized_completed.contains(&t_fin.id));

    assert_eq!(
        storage
            .get_resume_bitmap(t_missing.id)
            .await
            .expect("get")
            .expect("bm")
            .completed_bytes(),
        0
    );
    assert_eq!(
        storage
            .get_resume_bitmap(t_corrupt.id)
            .await
            .expect("get")
            .expect("bm")
            .completed_bytes(),
        0
    );
    assert_eq!(
        storage
            .get_resume_bitmap(t_crc.id)
            .await
            .expect("get")
            .expect("bm")
            .completed_bytes(),
        0
    );
    assert_eq!(
        storage
            .get_task(t_fin.id)
            .await
            .expect("get")
            .expect("task")
            .state,
        TransferState::Completed
    );

    #[cfg(unix)]
    {
        assert!(rep.failed_unsafe_paths.contains(&t_sym_id));
        assert_eq!(
            storage
                .get_task(t_sym_id)
                .await
                .expect("get")
                .expect("task")
                .state,
            TransferState::Failed
        );
        assert_eq!(
            fs::read(&outside_target).expect("outside"),
            b"DO_NOT_MODIFY"
        );
    }

    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn reconcile_checks_the_recorded_checksum_of_a_finalized_file() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(&tmp.path().join("state"))
        .await
        .expect("open");
    let ns = Namespace::default();
    let orig = fill_deterministic(0, 8192);
    let mut different = orig.clone();
    different[0] ^= 1;
    let crc = compute_part_header_crc32(&orig);

    let matched_dest = tmp.path().join("matched.bin");
    fs::write(&matched_dest, &orig).expect("write matched");
    let mut t_matched = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_matched.state = TransferState::Running;
    t_matched.staging_path = Some(tmp.path().join("matched.bin.part"));
    t_matched.destination = Some(matched_dest);
    storage.upsert_task(&t_matched).await.expect("upsert");
    storage
        .mark_chunk_done(t_matched.id, 8192, 0, 8192, Some(crc), 110)
        .await
        .expect("mark complete");

    let mismatched_dest = tmp.path().join("mismatched.bin");
    fs::write(&mismatched_dest, &different).expect("write mismatched");
    let mut t_mismatched = TransferTask::new(ns, TransferKind::Download, 8192, 100);
    t_mismatched.state = TransferState::Running;
    t_mismatched.staging_path = Some(tmp.path().join("mismatched.bin.part"));
    t_mismatched.destination = Some(mismatched_dest);
    storage.upsert_task(&t_mismatched).await.expect("upsert");
    storage
        .mark_chunk_done(t_mismatched.id, 8192, 0, 8192, Some(crc), 110)
        .await
        .expect("mark complete");

    let report = storage.reconcile_on_startup(500).await.expect("reconcile");
    assert_eq!(report.finalized_completed, [t_matched.id]);
    assert_eq!(report.bitmaps_reset, [t_mismatched.id]);
    let matched = storage
        .get_task(t_matched.id)
        .await
        .expect("get")
        .expect("task");
    assert_eq!(matched.state, TransferState::Completed);
    let mismatched = storage
        .get_task(t_mismatched.id)
        .await
        .expect("get")
        .expect("task");
    assert_eq!(mismatched.state, TransferState::Paused);
    assert_eq!(
        storage
            .get_resume_bitmap(t_mismatched.id)
            .await
            .expect("read bitmap")
            .expect("bitmap")
            .completed_bytes(),
        0
    );
    storage.shutdown().await.expect("shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn reconcile_rejects_non_regular_files_before_recording_progress() {
    use std::os::unix::net::UnixListener;

    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(&tmp.path().join("state"))
        .await
        .expect("open");
    let socket_path = tmp.path().join("special");
    let _listener = UnixListener::bind(&socket_path).expect("bind socket");

    let mut t_dest = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    t_dest.staging_path = Some(tmp.path().join("dest_missing.part"));
    t_dest.destination = Some(socket_path.clone());
    storage.upsert_task(&t_dest).await.expect("upsert");

    let mut t_staging = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    t_staging.staging_path = Some(socket_path);
    t_staging.destination = Some(tmp.path().join("staged.bin"));
    storage.upsert_task(&t_staging).await.expect("upsert");

    let report = storage.reconcile_on_startup(500).await.expect("reconcile");
    assert_eq!(report.failed_unsafe_paths.len(), 2);
    assert!(report.failed_unsafe_paths.contains(&t_dest.id));
    assert!(report.failed_unsafe_paths.contains(&t_staging.id));
    let dest_task = storage
        .get_task(t_dest.id)
        .await
        .expect("get")
        .expect("task");
    assert_eq!(dest_task.state, TransferState::Failed);
    let staging_task = storage
        .get_task(t_staging.id)
        .await
        .expect("get")
        .expect("task");
    assert_eq!(staging_task.state, TransferState::Failed);
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn reconcile_resets_a_recorded_header_without_a_checksum() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(&tmp.path().join("state"))
        .await
        .expect("open");
    let part = tmp.path().join("header.part");
    fs::write(&part, [42u8; 4096]).expect("write partial data");
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    task.staging_path = Some(part);
    storage.upsert_task(&task).await.expect("upsert");
    storage
        .mark_chunk_done(task.id, 8192, 0, 4096, None, 110)
        .await
        .expect("mark");
    let report = storage.reconcile_on_startup(500).await.expect("reconcile");
    assert!(report.bitmaps_reset.contains(&task.id));
    assert_eq!(
        storage
            .get_resume_bitmap(task.id)
            .await
            .expect("read bitmap")
            .expect("bitmap")
            .completed_bytes(),
        0
    );
    storage.shutdown().await.expect("shutdown");
}

fn history_states(db_path: &Path, task_id: TransferId) -> Vec<String> {
    let conn = rusqlite::Connection::open(db_path).expect("ext open");
    let mut stmt = conn
        .prepare("SELECT final_state FROM transfer_history WHERE task_id = ?1 ORDER BY id;")
        .expect("prepare");
    stmt.query_map([task_id.to_string()], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

#[tokio::test]
async fn reconcile_walks_paused_and_failed_tasks_to_their_final_state() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open(StorageOptions::in_data_dir(tmp.path()))
        .await
        .expect("open");
    let ns = Namespace::default();

    // A paused download whose `.part` path is a directory fails through Queued.
    let dir_part = tmp.path().join("dir.part");
    fs::create_dir(&dir_part).expect("dir at staging path");
    let mut t_unsafe = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_unsafe.state = TransferState::Paused;
    t_unsafe.staging_path = Some(dir_part);
    t_unsafe.destination = Some(tmp.path().join("dir.bin"));
    storage.upsert_task(&t_unsafe).await.expect("upsert unsafe");

    // A failed download whose destination is already finalized completes through Queued and
    // Running.
    let orig = fill_deterministic(0, 8192);
    let fin_dest = tmp.path().join("failed_fin.bin");
    fs::write(&fin_dest, &orig).expect("write dest");
    let mut t_fin = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    t_fin.state = TransferState::Failed;
    t_fin.attempt = 2;
    t_fin.last_error = Some("network dropped".to_string());
    t_fin.staging_path = Some(tmp.path().join("failed_fin.bin.part"));
    t_fin.destination = Some(fin_dest);
    storage.upsert_task(&t_fin).await.expect("upsert finalized");
    storage
        .mark_chunk_done(t_fin.id, 8192, 0, 8192, None, 110)
        .await
        .expect("mark complete");

    let rep = storage.reconcile_on_startup(500).await.expect("reconcile");
    assert_eq!(rep.failed_unsafe_paths, vec![t_unsafe.id]);
    assert_eq!(rep.finalized_completed, vec![t_fin.id]);

    let unsafe_task = storage
        .get_task(t_unsafe.id)
        .await
        .expect("get unsafe")
        .expect("unsafe task");
    assert_eq!(unsafe_task.state, TransferState::Failed);
    assert_eq!(
        unsafe_task.last_error.as_deref(),
        Some("unsafe non-regular file at transfer path")
    );
    assert_eq!(unsafe_task.updated_at_ms, 500);
    assert_eq!(history_states(storage.db_path(), t_unsafe.id), ["failed"]);

    let fin_task = storage
        .get_task(t_fin.id)
        .await
        .expect("get finalized")
        .expect("finalized task");
    assert_eq!(fin_task.state, TransferState::Completed);
    assert_eq!(fin_task.attempt, 3);
    assert_eq!(fin_task.last_error, None);
    assert_eq!(history_states(storage.db_path(), t_fin.id), ["completed"]);

    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn reconcile_failing_mid_walk_leaves_the_task_in_its_original_state() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open(StorageOptions::in_data_dir(tmp.path()))
        .await
        .expect("open");

    let dir_part = tmp.path().join("dir.part");
    fs::create_dir(&dir_part).expect("dir at staging path");
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    task.state = TransferState::Paused;
    task.staging_path = Some(dir_part);
    task.destination = Some(tmp.path().join("dir.bin"));
    storage.upsert_task(&task).await.expect("upsert");

    // Reject the last hop of the Paused -> Queued -> Failed walk.
    rusqlite::Connection::open(storage.db_path())
        .expect("ext open")
        .execute_batch(
            "PRAGMA busy_timeout = 5000;
             CREATE TRIGGER reject_failed BEFORE UPDATE ON tasks WHEN NEW.state = 'failed'
             BEGIN SELECT RAISE(ABORT, 'failed state rejected'); END;",
        )
        .expect("reject failed state");

    assert!(
        storage.reconcile_on_startup(500).await.is_err(),
        "the rejected hop must fail reconcile"
    );
    let stored = storage.get_task(task.id).await.expect("get").expect("task");
    assert_eq!(
        stored.state,
        TransferState::Paused,
        "a failed walk must not leave the task in an intermediate state"
    );
    assert_eq!(stored.updated_at_ms, task.updated_at_ms);

    storage.shutdown().await.expect("shutdown");
}
