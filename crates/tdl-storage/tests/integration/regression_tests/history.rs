use super::*;
use tdl_storage::{TaskClaimOutcome, TaskClaimPrecondition, TaskClaimSpec, TaskStateUpdateOutcome};

#[tokio::test]
async fn transfer_history_times_each_run_without_changing_creation_order() {
    let tmp = tempdir().expect("tempdir");
    let ns = Namespace::default();
    let task = TransferTask::new(ns.clone(), TransferKind::Download, 4096, 1_000);
    for start in [1_000, 101_000] {
        let store = StorageHandle::open_in_dir(tmp.path())
            .await
            .expect("storage");
        let claim = store
            .claim_task_running(TaskClaimSpec {
                task: task.clone(),
                restart: start != 1_000,
                precondition: TaskClaimPrecondition::Any,
                part_header_crc32: None,
                metadata_update: None,
                now_ms: start,
            })
            .await
            .expect("claim");
        assert!(matches!(claim, TaskClaimOutcome::Claimed { .. }));
        store
            .update_task_state(
                task.id,
                TransferState::WaitingRateLimit,
                None,
                Some(start + 50),
                start + 10,
            )
            .await
            .expect("wait");
        store
            .update_task_state(task.id, TransferState::Running, None, None, start + 50)
            .await
            .expect("continue");
        store.shutdown().await.expect("close");

        let store = StorageHandle::open_in_dir(tmp.path())
            .await
            .expect("reopen");
        let saved = store
            .update_task_state(task.id, TransferState::Completed, None, None, start + 100)
            .await
            .expect("complete");
        assert_eq!(saved.created_at_ms, 1_000);
        assert!(
            store
                .get_app_metadata(&format!("task_started:{}", task.id))
                .await
                .expect("run timer")
                .is_none()
        );
        let history = store.query_history(&ns, 10).await.expect("history");
        assert_eq!(history.len(), if start == 1_000 { 1 } else { 2 });
        assert_eq!(history[0].completed_at_ms, start + 100);
        assert_eq!(history[0].duration_ms, 100);
        assert_eq!(history.last().expect("first run").duration_ms, 100);
        store.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn history_excludes_idle_time_on_cancellation_and_retry() {
    use TransferState::{Canceled, Completed, Failed, Paused, Queued, Running};
    let tmp = tempdir().expect("tempdir");
    let ns = Namespace::default();
    let store = StorageHandle::open_in_dir(tmp.path()).await.expect("store");
    for (state, requeue) in [
        (Paused, false),
        (Failed, false),
        (Paused, true),
        (Failed, true),
    ] {
        let task = TransferTask::new(ns.clone(), TransferKind::Download, 4096, 1_000);
        store.upsert_task(&task).await.expect("seed");
        store
            .update_task_state(task.id, Running, None, None, 1_100)
            .await
            .expect("run");
        store
            .update_task_state(task.id, state, None, None, 1_150)
            .await
            .expect("stop");
        if state == Paused {
            // Startup can reset a missing partial file long after the pause.
            store
                .reset_bitmap(task.id, 4096, 96_000)
                .await
                .expect("reset during recovery");
        }
        if requeue {
            store
                .update_task_state(task.id, Queued, None, None, 100_000)
                .await
                .expect("queued but not running");
        }
        store
            .update_task_state_via(
                task.id,
                if state == Failed && !requeue {
                    &[Queued]
                } else {
                    &[]
                },
                Canceled,
                None,
                None,
                101_150,
            )
            .await
            .expect("cancel later");
        let history = store.query_history(&ns, 10).await.expect("history");
        let canceled = history
            .iter()
            .find(|row| row.task_id == task.id && row.final_state == Canceled)
            .expect("canceled");
        assert_eq!(canceled.duration_ms, if state == Failed { 0 } else { 50 });
        assert_eq!(canceled.completed_at_ms, 101_150);
    }
    let retry = TransferTask::new(ns.clone(), TransferKind::Upload, 4096, 2_000);
    store.upsert_task(&retry).await.expect("seed retry");
    for (state, time) in [
        (Running, 2_010),
        (Failed, 2_030),
        (Queued, 2_100),
        (Running, 200_000),
        (Completed, 200_060),
    ] {
        store
            .update_task_state(retry.id, state, None, None, time)
            .await
            .expect("retry step");
    }
    let durations: Vec<_> = store
        .query_history(&ns, 10)
        .await
        .expect("history")
        .into_iter()
        .filter(|row| row.task_id == retry.id)
        .map(|row| row.duration_ms)
        .collect();
    assert_eq!(durations, vec![60, 20]);
    store.shutdown().await.expect("close");
}

async fn paused_upload() -> (
    tempfile::TempDir,
    StorageHandle,
    StorageHandle,
    TransferTask,
) {
    let dir = tempdir().expect("tempdir");
    let handle_a = StorageHandle::open_in_dir(dir.path())
        .await
        .expect("open A");
    let handle_b = StorageHandle::open_in_dir(dir.path())
        .await
        .expect("open B");

    let ns = Namespace::default();
    let mut seed = TransferTask::new(ns, TransferKind::Upload, 16_384, 100);
    seed.state = TransferState::Paused;
    let task_id = seed.id;
    let meta_key = format!("upload_state:{task_id}");
    handle_a.upsert_task(&seed).await.expect("seed task");
    handle_a
        .save_app_metadata(&meta_key, "{\"file_id\":1}", 100)
        .await
        .expect("seed metadata");
    (dir, handle_a, handle_b, seed)
}

fn claim(seed: &TransferTask, now_ms: i64, file_id: i32) -> TaskClaimSpec {
    TaskClaimSpec {
        task: TransferTask {
            updated_at_ms: now_ms,
            ..seed.clone()
        },
        restart: false,
        precondition: TaskClaimPrecondition::for_resume(Some(seed)),
        part_header_crc32: None,
        metadata_update: Some((
            format!("upload_state:{}", seed.id),
            Some(format!(r#"{{"file_id":{file_id}}}"#)),
        )),
        now_ms,
    }
}

#[tokio::test]
async fn missing_task_rejects_a_resume_but_accepts_a_new_claim() {
    let dir = tempdir().expect("tempdir");
    let store = StorageHandle::open_in_dir(dir.path()).await.expect("open");
    let task = TransferTask::new(Namespace::default(), TransferKind::Upload, 4096, 100);
    let mut spec = claim(&task, 200, 1);
    let stale = store
        .claim_task_running(spec.clone())
        .await
        .expect("resume");
    assert!(matches!(stale, TaskClaimOutcome::Stale));
    assert!(store.get_task(task.id).await.expect("task").is_none());
    let key = format!("upload_state:{}", task.id);
    assert!(
        store
            .get_app_metadata(&key)
            .await
            .expect("metadata")
            .is_none()
    );

    spec.precondition = TaskClaimPrecondition::for_resume(None);
    let result = store.claim_task_running(spec).await.expect("create");
    assert!(matches!(result, TaskClaimOutcome::Claimed {
        prev_state: TransferState::Queued, task
    } if task.state == TransferState::Running));
    store.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn checked_staging_survives_stream_finalization() {
    let dir = tempdir().expect("tempdir");
    let store = StorageHandle::open_in_dir(dir.path()).await.expect("open");
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 0, 100);
    task.staging_path = Some(dir.path().join("stream.part"));
    let key = TaskClaimSpec::download_policy_key(task.id);
    let claim = store
        .claim_task_running(TaskClaimSpec {
            task,
            precondition: TaskClaimPrecondition::Absent,
            restart: false,
            part_header_crc32: None,
            metadata_update: Some((key, Some(TaskClaimSpec::CHECKED_DOWNLOAD.into()))),
            now_ms: 100,
        })
        .await
        .expect("claim");
    let TaskClaimOutcome::Claimed { mut task, .. } = claim else {
        panic!("expected a new claim");
    };
    task.bitmap = ChunkBitmap::new(3);
    task.bitmap.mark_range_done(0, 3);
    let mut checks = tdl_storage::StreamChecks::default();
    checks.record(0, b"ab").expect("first chunk");
    checks.record(2, b"c").expect("last chunk");
    store
        .upsert_task_with_checks(&task, None, checks)
        .await
        .expect("EOF");

    // Older readers must still see an unusable staging name after the upsert.
    let db = rusqlite::Connection::open(store.db_path()).expect("database");
    let raw: String = db
        .query_row("SELECT staging_path FROM tasks", [], |row| row.get(0))
        .expect("staging path");
    assert!(raw.starts_with('\0'));
    assert_eq!(
        store.get_task(task.id).await.expect("read").as_ref(),
        Some(task.as_ref())
    );
    store
        .update_task_state(task.id, TransferState::Failed, None, None, 200)
        .await
        .expect("interrupted publication");
    let saved = dir.path().join("stream");
    std::fs::write(&saved, b"abx").expect("changed last byte");
    let valid = store
        .verify_download_chunks(task.id, saved, task.bitmap.clone())
        .await
        .expect("verify");
    assert_eq!(valid.completed_bytes(), 2);
    // Older restart code cancels a mapped retry before starting a fresh task.
    // Only a plan-aware transition releases the policy before changing state.
    for state in ["running", "completed", "canceled"] {
        let err = db
            .execute("UPDATE tasks SET state = ?1", [state])
            .expect_err("unapproved transition");
        assert!(err.to_string().contains("--expect-plan"), "{state}: {err}");
    }
    store
        .update_task_state_via(
            task.id,
            &[TransferState::Queued],
            TransferState::Canceled,
            None,
            None,
            300,
        )
        .await
        .expect("explicit cancellation");
    store.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn ignored_claim_write_leaves_the_previous_task_and_metadata_intact() {
    let (_dir, writer, reader, seed) = paused_upload().await;
    let db = rusqlite::Connection::open(writer.db_path()).expect("database");
    for target in [
        "tasks",
        "chunk_bitmaps",
        "app_metadata WHEN NEW.key GLOB 'upload_state:*'",
    ] {
        db.execute_batch(&format!(
            "CREATE TRIGGER skip_write BEFORE UPDATE ON {target} BEGIN SELECT RAISE(IGNORE); END;"
        ))
        .expect("simulate an ignored row");
        let (ack, receipt) = tokio::sync::oneshot::channel();
        let result = writer
            .claim_task_running_with_receipt(claim(&seed, 200, 2), Some(ack))
            .await;
        assert!(result.is_err(), "{target}: {result:?}");
        assert!(receipt.await.is_err());
        assert_eq!(
            reader.get_task(seed.id).await.expect("read"),
            Some(seed.clone())
        );
        assert_eq!(
            reader
                .get_app_metadata(&format!("upload_state:{}", seed.id))
                .await
                .expect("metadata")
                .as_deref(),
            Some(r#"{"file_id":1}"#)
        );
        assert!(
            reader
                .get_app_metadata(&format!("task_started:{}", seed.id))
                .await
                .expect("clock")
                .is_none()
        );
        db.execute_batch("DROP TRIGGER skip_write").expect("reset");
    }
    writer.shutdown().await.expect("shutdown");
    reader.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn ignored_transition_or_history_insert_does_not_finish_a_task() {
    let (_dir, writer, reader, seed) = paused_upload().await;
    let db = rusqlite::Connection::open(writer.db_path()).expect("database");
    for operation in ["UPDATE OF state ON tasks", "INSERT ON transfer_history"] {
        db.execute_batch(&format!(
            "CREATE TRIGGER skip_write BEFORE {operation} BEGIN SELECT RAISE(IGNORE); END;"
        ))
        .expect("simulate an ignored row");
        let result = writer
            .update_task_state(seed.id, TransferState::Canceled, None, None, 200)
            .await;
        assert!(result.is_err(), "{operation}: {result:?}");
        assert_eq!(
            reader.get_task(seed.id).await.expect("read"),
            Some(seed.clone())
        );
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM transfer_history", [], |row| {
                row.get(0)
            })
            .expect("history");
        assert_eq!(count, 0);
        assert!(
            reader
                .get_app_metadata(&format!("upload_state:{}", seed.id))
                .await
                .expect("metadata")
                .is_some()
        );
        db.execute_batch("DROP TRIGGER skip_write").expect("reset");
    }
    writer.shutdown().await.expect("shutdown");
    reader.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn claim_task_running_serializes_across_independent_storage_handles() {
    let (_dir, handle_a, handle_b, seed) = paused_upload().await;
    let task_id = seed.id;
    let meta_key = format!("upload_state:{task_id}");
    let (ack_a, receipt_a) = tokio::sync::oneshot::channel();
    let (ack_b, receipt_b) = tokio::sync::oneshot::channel();
    let (res_a, res_b) = tokio::join!(
        handle_a.claim_task_running_with_receipt(claim(&seed, 200, 2), Some(ack_a)),
        handle_b.claim_task_running_with_receipt(claim(&seed, 201, 3), Some(ack_b)),
    );
    let results = [
        (res_a.expect("claim A"), receipt_a.await, r#"{"file_id":2}"#),
        (res_b.expect("claim B"), receipt_b.await, r#"{"file_id":3}"#),
    ];
    let mut winners = 0;
    for (outcome, receipt, metadata) in results {
        match outcome {
            TaskClaimOutcome::Claimed { prev_state, task } => {
                receipt.expect("winner receipt");
                winners += 1;
                assert_eq!(prev_state, TransferState::Paused);
                assert_eq!(task.state, TransferState::Running);
                assert_eq!(task.attempt, 1);
                assert_eq!(handle_a.get_task(task_id).await.expect("read"), Some(*task));
                assert_eq!(
                    handle_b
                        .get_app_metadata(&meta_key)
                        .await
                        .expect("metadata")
                        .as_deref(),
                    Some(metadata)
                );
            }
            TaskClaimOutcome::AlreadyActive => assert!(receipt.is_err()),
            other => panic!("unexpected claim result: {other:?}"),
        }
    }
    assert_eq!(winners, 1);
    handle_b.shutdown().await.expect("shutdown B");
    handle_a.shutdown().await.expect("shutdown A");
}

#[tokio::test]
async fn stale_state_changes_and_claims_do_not_mutate_the_winning_upload() {
    let (_dir, handle_a, handle_b, seed) = paused_upload().await;
    let task_id = seed.id;
    let meta_key = format!("upload_state:{task_id}");
    let TaskClaimOutcome::Claimed { task, .. } = handle_a
        .claim_task_running(claim(&seed, 200, 2))
        .await
        .expect("claim")
    else {
        panic!("expected initial claim");
    };
    // Conditional state transition rejects a stale expected_from without mutating SQLite.
    let mismatch = handle_b
        .update_task_state_if(
            task_id,
            TransferState::Paused,
            &[],
            TransferState::Canceled,
            Some("stale cancel".to_string()),
            None,
            250,
        )
        .await
        .expect("conditional update");
    assert!(
        matches!(
            mismatch,
            TaskStateUpdateOutcome::StateMismatch(TransferState::Running)
        ),
        "expected StateMismatch(Running), got {mismatch:?}"
    );
    assert_eq!(handle_a.get_task(task_id).await.expect("read"), Some(*task));

    // Pause the task via conditional transition matching Running, then verify a claim using the
    // stale pre-claim snapshot (attempt=0, updated_at_ms=100) returns Stale without mutating.
    let paused = handle_a
        .update_task_state_if(
            task_id,
            TransferState::Running,
            &[],
            TransferState::Paused,
            Some("paused".to_string()),
            None,
            260,
        )
        .await
        .expect("pause matching Running");
    let TaskStateUpdateOutcome::Updated(row) = paused else {
        panic!("expected pause")
    };
    assert_eq!(row.state, TransferState::Paused);
    // Check each part of the version independently as well as a fully stale snapshot.
    let version = |state, attempt, updated_at_ms| TaskClaimPrecondition::Matches {
        state,
        attempt,
        updated_at_ms,
    };
    for precondition in [
        TaskClaimPrecondition::Absent,
        TaskClaimPrecondition::for_resume(Some(&seed)),
        version(TransferState::Queued, row.attempt, row.updated_at_ms),
        version(row.state, seed.attempt, row.updated_at_ms),
        version(row.state, row.attempt, seed.updated_at_ms),
    ] {
        let stale = handle_b
            .claim_task_running(TaskClaimSpec {
                precondition,
                ..claim(&seed, 270, 999)
            })
            .await
            .expect("stale claim");
        assert!(
            matches!(stale, TaskClaimOutcome::Stale),
            "{precondition:?}: {stale:?}"
        );
    }
    assert_eq!(
        handle_a
            .get_app_metadata(&meta_key)
            .await
            .expect("metadata")
            .as_deref(),
        Some(r#"{"file_id":2}"#)
    );
    assert_eq!(handle_b.get_task(task_id).await.expect("read"), Some(*row));
    handle_b.shutdown().await.expect("shutdown B");
    handle_a.shutdown().await.expect("shutdown A");
}

#[tokio::test]
async fn cancel_clears_upload_metadata_and_restart_preserves_creation_time() {
    let (_dir, handle_a, handle_b, seed) = paused_upload().await;
    let task_id = seed.id;
    let meta_key = format!("upload_state:{task_id}");
    // Terminal upload transition deletes `upload_state:{id}` atomically inside the same tx.
    let canceled = handle_a
        .update_task_state_if(
            task_id,
            TransferState::Paused,
            &[],
            TransferState::Canceled,
            Some("canceled".to_string()),
            None,
            280,
        )
        .await
        .expect("cancel matching Paused");
    assert!(matches!(
        canceled,
        TaskStateUpdateOutcome::Updated(ref t) if t.state == TransferState::Canceled
    ));
    assert_eq!(
        handle_a
            .get_app_metadata(&meta_key)
            .await
            .expect("get meta"),
        None,
        "terminal upload transition must atomically delete upload_state"
    );

    // Restarting an existing row must preserve SQLite's `created_at_ms` in the returned task.
    let mut restart_seed = seed.clone();
    restart_seed.created_at_ms = 999;
    let restarted = handle_b
        .claim_task_running(TaskClaimSpec {
            task: restart_seed,
            restart: true,
            precondition: TaskClaimPrecondition::Any,
            part_header_crc32: None,
            metadata_update: None,
            now_ms: 300,
        })
        .await
        .expect("restart claim");
    let TaskClaimOutcome::Claimed {
        task: restarted, ..
    } = restarted
    else {
        panic!("expected Claimed on restart, got {restarted:?}");
    };
    let fetched_after_restart = handle_a
        .get_task(task_id)
        .await
        .expect("get after restart")
        .expect("row");
    assert_eq!(
        restarted.created_at_ms, seed.created_at_ms,
        "restart claim must preserve original created_at_ms"
    );
    assert_eq!(*restarted, fetched_after_restart);

    handle_b.shutdown().await.expect("shutdown B");
    handle_a.shutdown().await.expect("shutdown A");
}
