use super::*;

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
            .claim_task_running(tdl_storage::TaskClaimSpec {
                task: task.clone(),
                restart: start != 1_000,
                precondition: tdl_storage::TaskClaimPrecondition::Any,
                part_header_crc32: None,
                metadata_update: None,
                now_ms: start,
            })
            .await
            .expect("claim");
        assert!(matches!(
            claim,
            tdl_storage::TaskClaimOutcome::Claimed { .. }
        ));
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

#[tokio::test]
async fn claim_task_running_serializes_across_independent_storage_handles() {
    let dir = tempdir().expect("tempdir");
    let handle_a = StorageHandle::open_in_dir(dir.path())
        .await
        .expect("open A");
    let handle_b = StorageHandle::open_in_dir(dir.path())
        .await
        .expect("open B");

    let ns = Namespace::default();
    let mut seed = TransferTask::new(ns.clone(), TransferKind::Upload, 16_384, 100);
    seed.state = TransferState::Paused;
    let task_id = seed.id;
    let meta_key = format!("upload_state:{task_id}");
    handle_a.upsert_task(&seed).await.expect("seed task");
    handle_a
        .save_app_metadata(&meta_key, "{\"file_id\":1}", 100)
        .await
        .expect("seed meta");

    let mut cand_a = seed.clone();
    cand_a.updated_at_ms = 200;
    let mut cand_b = seed.clone();
    cand_b.updated_at_ms = 201;

    let (ack_a, receipt_a) = tokio::sync::oneshot::channel();
    let (ack_b, receipt_b) = tokio::sync::oneshot::channel();
    let (res_a, res_b) = tokio::join!(
        handle_a.claim_task_running_with_receipt(
            tdl_storage::TaskClaimSpec {
                task: cand_a,
                restart: false,
                precondition: tdl_storage::TaskClaimPrecondition::Matches {
                    state: seed.state,
                    attempt: seed.attempt,
                    updated_at_ms: seed.updated_at_ms,
                },
                part_header_crc32: None,
                metadata_update: Some((meta_key.clone(), Some("{\"file_id\":2}".to_string()))),
                now_ms: 200,
            },
            Some(ack_a)
        ),
        handle_b.claim_task_running_with_receipt(
            tdl_storage::TaskClaimSpec {
                task: cand_b,
                restart: false,
                precondition: tdl_storage::TaskClaimPrecondition::Matches {
                    state: seed.state,
                    attempt: seed.attempt,
                    updated_at_ms: seed.updated_at_ms,
                },
                part_header_crc32: None,
                metadata_update: Some((meta_key.clone(), Some("{\"file_id\":3}".to_string()))),
                now_ms: 201,
            },
            Some(ack_b)
        ),
    );

    let out_a = res_a.expect("claim A");
    let out_b = res_b.expect("claim B");
    assert_eq!(
        receipt_a.await.is_ok(),
        matches!(out_a, tdl_storage::TaskClaimOutcome::Claimed { .. })
    );
    assert_eq!(
        receipt_b.await.is_ok(),
        matches!(out_b, tdl_storage::TaskClaimOutcome::Claimed { .. })
    );
    let (winner_meta, winner_attempt) = match (&out_a, &out_b) {
        (
            tdl_storage::TaskClaimOutcome::Claimed { prev_state, task },
            tdl_storage::TaskClaimOutcome::AlreadyActive,
        ) => {
            assert_eq!(*prev_state, TransferState::Paused);
            assert_eq!(task.state, TransferState::Running);
            ("{\"file_id\":2}", task.attempt)
        }
        (
            tdl_storage::TaskClaimOutcome::AlreadyActive,
            tdl_storage::TaskClaimOutcome::Claimed { prev_state, task },
        ) => {
            assert_eq!(*prev_state, TransferState::Paused);
            assert_eq!(task.state, TransferState::Running);
            ("{\"file_id\":3}", task.attempt)
        }
        other => panic!("expected exactly one Claimed and one AlreadyActive, got {other:?}"),
    };
    assert_eq!(winner_attempt, 1);

    let persisted = handle_a.get_task(task_id).await.expect("get").expect("row");
    assert_eq!(persisted.state, TransferState::Running);
    assert_eq!(
        handle_a
            .get_app_metadata(&meta_key)
            .await
            .expect("get meta")
            .as_deref(),
        Some(winner_meta),
        "loser must not overwrite winner's upload_state metadata"
    );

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
            tdl_storage::TaskStateUpdateOutcome::StateMismatch(TransferState::Running)
        ),
        "expected StateMismatch(Running), got {mismatch:?}"
    );
    assert_eq!(
        handle_a
            .get_task(task_id)
            .await
            .expect("get")
            .expect("row")
            .state,
        TransferState::Running
    );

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
    assert!(matches!(
        paused,
        tdl_storage::TaskStateUpdateOutcome::Updated(ref t) if t.state == TransferState::Paused
    ));

    let stale = handle_b
        .claim_task_running(tdl_storage::TaskClaimSpec {
            task: seed.clone(),
            restart: false,
            precondition: tdl_storage::TaskClaimPrecondition::Matches {
                state: TransferState::Paused,
                attempt: 0,
                updated_at_ms: 100,
            },
            part_header_crc32: None,
            metadata_update: Some((meta_key.clone(), Some("{\"file_id\":999}".to_string()))),
            now_ms: 270,
        })
        .await
        .expect("stale claim");
    assert!(
        matches!(stale, tdl_storage::TaskClaimOutcome::Stale),
        "expected Stale, got {stale:?}"
    );
    assert_eq!(
        handle_a
            .get_app_metadata(&meta_key)
            .await
            .expect("get meta")
            .as_deref(),
        Some(winner_meta),
        "stale claim must not overwrite persisted upload_state"
    );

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
        tdl_storage::TaskStateUpdateOutcome::Updated(ref t) if t.state == TransferState::Canceled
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
        .claim_task_running(tdl_storage::TaskClaimSpec {
            task: restart_seed,
            restart: true,
            precondition: tdl_storage::TaskClaimPrecondition::Any,
            part_header_crc32: None,
            metadata_update: None,
            now_ms: 300,
        })
        .await
        .expect("restart claim");
    let tdl_storage::TaskClaimOutcome::Claimed {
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
