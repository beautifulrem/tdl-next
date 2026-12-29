use super::*;

#[test]
fn vanished_stored_transfer_does_not_leave_an_active_row() {
    use tdl_core::TransferKind;

    let mut app = mono_app();
    let now = Instant::now();
    let mut external = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    external.state = TransferState::Running;
    let external_id = external.id;
    let mut local = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    local.state = TransferState::Running;
    let local_id = local.id;

    app.transfers
        .apply_tasks_loaded_at(vec![external, local], now);
    assert_eq!(app.filtered_active_transfers().len(), 2);
    app.transfers
        .live_snapshots
        .get_mut(&local_id)
        .expect("local snapshot")
        .target_workers = 1;

    app.transfers.apply_tasks_loaded_at(Vec::new(), now);
    assert!(!app.transfers.live_snapshots.contains_key(&external_id));
    assert_eq!(
        app.filtered_active_transfers()
            .iter()
            .map(|t| t.task_id)
            .collect::<Vec<_>>(),
        vec![local_id]
    );
}

#[test]
fn tasks_loaded_prunes_terminal_live_snapshots_unless_storage_lags_active() {
    let mut app = mono_app();
    let now = Instant::now();
    let mut lagging = TransferTask::new(Namespace::default(), TransferKind::Download, 1024, 100);
    lagging.state = TransferState::Running;
    let lagging_id = lagging.id;

    let mut finished = TransferTask::new(Namespace::default(), TransferKind::Download, 1024, 200);
    finished.state = TransferState::Completed;
    let finished_id = finished.id;

    for (id, state) in [
        (lagging_id, TransferState::Completed),
        (finished_id, TransferState::Completed),
    ] {
        app.transfers.live_snapshots.insert(
            id,
            TaskProgressSnapshot {
                state,
                ..TaskProgressSnapshot::queued(
                    id,
                    Namespace::default(),
                    TransferKind::Download,
                    1024,
                    500,
                )
            },
        );
    }

    app.transfers
        .apply_tasks_loaded_at(vec![lagging, finished], now);
    assert!(
        app.transfers.live_snapshots.contains_key(&lagging_id),
        "terminal snapshot must stay while persisted storage still lags as active"
    );
    assert!(
        !app.transfers.live_snapshots.contains_key(&finished_id),
        "terminal snapshot must be pruned once persisted storage agrees it is inactive"
    );
    assert!(
        app.filtered_active_transfers().is_empty(),
        "lagging active row in storage must not resurrect completed task"
    );
}

#[test]
fn external_transfer_rates_use_local_receipt_time_and_leave_engine_stats_untouched() {
    use std::time::Duration;

    use tdl_core::TransferKind;

    let mut app = mono_app();
    let ns = Namespace::default();
    let total = 40 * 1024 * 1024;
    let ten_mib = 10 * 1024 * 1024;
    let task_id = TransferId::new();
    let mut first = TransferTask::new(ns.clone(), TransferKind::Download, total, 10_000);
    first.id = task_id;
    first.state = TransferState::Running;
    first.bitmap.mark_range_done(0, ten_mib);

    let t0 = Instant::now();
    app.transfers.apply_tasks_loaded_at(vec![first.clone()], t0);
    assert_eq!(app.transfers.live_snapshots[&task_id].bytes_per_sec, 0);

    let mut second = first.clone();
    second.bitmap.mark_range_done(ten_mib, ten_mib);
    assert_eq!(second.updated_at_ms, first.updated_at_ms);
    app.transfers
        .apply_tasks_loaded_at(vec![second.clone()], t0 + Duration::from_secs(2));

    let snap = &app.transfers.live_snapshots[&task_id];
    let expected_bps = 5 * 1024 * 1024;
    assert!(
        snap.bytes_per_sec.abs_diff(expected_bps) <= 1024,
        "bps={} expected≈{}",
        snap.bytes_per_sec,
        expected_bps
    );
    assert_eq!(snap.eta_seconds, Some(4));

    let mut restarted = first;
    restarted.bitmap = tdl_core::ChunkBitmap::new(total);
    app.transfers
        .apply_tasks_loaded_at(vec![restarted.clone()], t0 + Duration::from_secs(3));
    let snap = &app.transfers.live_snapshots[&task_id];
    assert_eq!(snap.bytes_done, 0);
    assert_eq!(snap.bytes_per_sec, 0, "reset must clear old rate");
    assert_eq!(snap.eta_seconds, None);

    restarted.bitmap.mark_range_done(0, ten_mib);
    app.transfers
        .apply_tasks_loaded_at(vec![restarted], t0 + Duration::from_secs(4));
    let snap = &app.transfers.live_snapshots[&task_id];
    assert_eq!(
        snap.bytes_per_sec, ten_mib,
        "measure from the reset, not the old watermark"
    );
    assert_eq!(snap.eta_seconds, Some(3));

    let mut completed = second;
    completed.state = TransferState::Completed;
    app.transfers
        .apply_tasks_loaded_at(vec![completed], t0 + Duration::from_secs(5));
    assert!(!app.transfers.external_samples.contains_key(&task_id));

    let engine_task_id = TransferId::new();
    let mut engine_task = TransferTask::new(ns, TransferKind::Download, total, 20_000);
    engine_task.id = engine_task_id;
    engine_task.state = TransferState::Running;
    engine_task.bitmap.mark_range_done(0, ten_mib);
    app.transfers.live_snapshots.insert(
        engine_task_id,
        TaskProgressSnapshot {
            task_id: engine_task_id,
            namespace: engine_task.namespace.clone(),
            kind: engine_task.kind,
            state: TransferState::Running,
            bytes_done: 111,
            total_bytes: total,
            chunks_done: 7,
            total_chunks: 40,
            bytes_per_sec: 123_456,
            eta_seconds: Some(9),
            active_workers: 4,
            target_workers: 4,
            updated_at_ms: 99_999,
        },
    );
    app.transfers
        .apply_tasks_loaded_at(vec![engine_task], t0 + Duration::from_secs(6));
    let engine_snap = &app.transfers.live_snapshots[&engine_task_id];
    assert_eq!(engine_snap.bytes_done, 111);
    assert_eq!(engine_snap.chunks_done, 7);
    assert_eq!(engine_snap.bytes_per_sec, 123_456);
    assert_eq!(engine_snap.eta_seconds, Some(9));
}

#[test]
fn live_snapshots_clear_eta_ignore_stale_paused_polls_and_prune_settled_paused() {
    let mut app = mono_app();
    let ns = Namespace::default();
    let task_id = TransferId::new();
    let now = Instant::now();

    app.apply_engine_event(EngineEvent::TransferProgress(TaskProgressSnapshot {
        task_id,
        namespace: ns.clone(),
        kind: TransferKind::Download,
        state: TransferState::Running,
        bytes_done: 500,
        total_bytes: 1000,
        chunks_done: 1,
        total_chunks: 2,
        bytes_per_sec: 250,
        eta_seconds: Some(2),
        active_workers: 2,
        target_workers: 4,
        updated_at_ms: 200,
    }));

    // A stale Paused poll (updated_at_ms=100 < 200) must not overwrite live Running state.
    let mut stale_paused = TransferTask::new(ns.clone(), TransferKind::Download, 1000, 100);
    stale_paused.id = task_id;
    stale_paused.state = TransferState::Paused;
    app.transfers.apply_tasks_loaded_at(vec![stale_paused], now);
    assert_eq!(
        app.transfers.live_snapshots[&task_id].state,
        TransferState::Running
    );

    // Pausing clears rate, ETA, active_workers, and target_workers.
    app.apply_engine_event(EngineEvent::TaskStateChanged {
        task_id,
        from: Some(TransferState::Running),
        to: TransferState::Paused,
        reason: Some("paused".into()),
        at_ms: 300,
    });
    let paused_snap = &app.transfers.live_snapshots[&task_id];
    assert_eq!(paused_snap.state, TransferState::Paused);
    assert_eq!(paused_snap.bytes_per_sec, 0);
    assert_eq!(paused_snap.eta_seconds, None);
    assert_eq!(paused_snap.active_workers, 0);
    assert_eq!(paused_snap.target_workers, 0);

    // Once persisted storage agrees the task is Paused, it is pruned from live_snapshots.
    let mut settled_paused = TransferTask::new(ns, TransferKind::Download, 1000, 300);
    settled_paused.id = task_id;
    settled_paused.state = TransferState::Paused;
    app.transfers.apply_tasks_loaded_at(
        vec![settled_paused],
        now + std::time::Duration::from_secs(1),
    );
    assert!(
        !app.transfers.live_snapshots.contains_key(&task_id),
        "settled paused snapshot must be pruned from live_snapshots"
    );
}

#[test]
fn lag_recovery_removes_evicted_local_work_but_preserves_other_processes() {
    let mut app = mono_app();
    let namespace = Namespace::default();
    let mut local = TransferTask::new(namespace.clone(), TransferKind::Download, 4096, 1);
    local.state = TransferState::Running;
    let mut external = local.clone();
    external.id = TransferId::new();
    app.transfers
        .apply_tasks_loaded_at(vec![local.clone(), external.clone()], Instant::now());
    let mut running = TaskProgressSnapshot {
        state: TransferState::Running,
        target_workers: 2,
        bytes_per_sec: 1000,
        ..TaskProgressSnapshot::queued(local.id, namespace.clone(), TransferKind::Download, 4096, 2)
    };
    app.apply_engine_event(EngineEvent::TransferProgress(running.clone()));
    let snapshot = Box::new(tdl_engine::EngineSnapshot {
        tasks: Vec::new(),
        pool: DcPoolTelemetry::default(),
    });
    // An ordinary refresh may have been taken before the progress event.
    app.apply_worker_update(WorkerUpdate::EngineSnapshot(snapshot.clone()));
    assert_eq!(app.total_speed(), 1000);
    app.apply_worker_update(WorkerUpdate::ProgressResync {
        namespace,
        snapshot,
    });
    assert_eq!(app.total_speed(), 0);
    let rows = app.filtered_active_transfers();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].task_id, external.id);
    running.task_id = TransferId::new();
    app.apply_engine_event(EngineEvent::TransferProgress(running));
    app.transfers
        .apply_tasks_loaded_at(vec![external], Instant::now());
    assert_eq!(app.filtered_active_transfers().len(), 2);
    assert_eq!(app.total_speed(), 1000);
    assert!(!app.transfers.live_snapshots.contains_key(&local.id));
}

fn paused_progress(task_id: TransferId, updated_at_ms: i64) -> TaskProgressSnapshot {
    TaskProgressSnapshot {
        task_id,
        namespace: Namespace::default(),
        kind: TransferKind::Download,
        state: TransferState::Paused,
        bytes_done: 512,
        total_bytes: 4096,
        chunks_done: 1,
        total_chunks: 8,
        bytes_per_sec: 0,
        eta_seconds: None,
        active_workers: 0,
        target_workers: 0,
        updated_at_ms,
    }
}

fn snapshot(progress: TaskProgressSnapshot) -> WorkerUpdate {
    WorkerUpdate::EngineSnapshot(Box::new(tdl_engine::EngineSnapshot {
        tasks: vec![progress],
        pool: DcPoolTelemetry::default(),
    }))
}

#[test]
fn waiting_snapshot_clears_live_rates_and_older_snapshots_cannot_override_running() {
    let mut app = mono_app();
    let id_wait = TransferId::new();
    app.apply_worker_update(snapshot(TaskProgressSnapshot {
        state: TransferState::WaitingRateLimit,
        bytes_per_sec: 900_000,
        eta_seconds: Some(10),
        active_workers: 4,
        target_workers: 4,
        ..paused_progress(id_wait, 1_000)
    }));
    let wait_snap = app
        .transfers
        .live_snapshots
        .get(&id_wait)
        .expect("wait snapshot");
    assert_eq!(wait_snap.bytes_per_sec, 0);
    assert_eq!(wait_snap.eta_seconds, None);
    assert_eq!(wait_snap.active_workers, 0);
    assert_eq!(app.total_speed(), 0);

    // Older out-of-order EngineSnapshot must not overwrite newer state.
    app.apply_engine_event(EngineEvent::TaskStateChanged {
        task_id: id_wait,
        from: Some(TransferState::WaitingRateLimit),
        to: TransferState::Running,
        reason: None,
        at_ms: 2_000,
    });
    app.apply_worker_update(snapshot(paused_progress(id_wait, 1_500)));
    assert_eq!(
        app.transfers.live_snapshots.get(&id_wait).map(|s| s.state),
        Some(TransferState::Running)
    );
}

#[test]
fn external_resume_ignores_stale_snapshots_progress_and_state_changes() {
    let mut app = mono_app();
    let mut ext_task = TransferTask::new(Namespace::default(), TransferKind::Download, 4096, 1_000);
    let id_ext = ext_task.id;
    ext_task.state = TransferState::Running;
    ext_task.updated_at_ms = 2_000;
    ext_task.bitmap.mark_range_done(0, 1024);
    let t0 = Instant::now();
    app.transfers
        .apply_tasks_loaded_at(vec![ext_task.clone()], t0);

    app.apply_worker_update(snapshot(TaskProgressSnapshot {
        bytes_per_sec: 50_000,
        eta_seconds: Some(5),
        active_workers: 2,
        target_workers: 4,
        ..paused_progress(id_ext, 1_000)
    }));

    ext_task.bitmap.mark_range_done(1024, 1024);
    ext_task.updated_at_ms = 3_000;
    app.transfers
        .apply_tasks_loaded_at(vec![ext_task], t0 + std::time::Duration::from_secs(1));
    let ext_snap = app
        .transfers
        .live_snapshots
        .get(&id_ext)
        .expect("ext snapshot");
    assert_eq!(ext_snap.state, TransferState::Running);
    assert_eq!(ext_snap.bytes_done, 2048);
    assert!(ext_snap.bytes_per_sec > 0);

    app.apply_engine_event(EngineEvent::TransferProgress(paused_progress(
        id_ext, 2_500,
    )));
    app.apply_engine_event(EngineEvent::TaskStateChanged {
        task_id: id_ext,
        from: Some(TransferState::Running),
        to: TransferState::Failed,
        reason: Some("stale".to_string()),
        at_ms: 2_600,
    });
    assert_eq!(
        app.transfers.live_snapshots[&id_ext].state,
        TransferState::Running
    );
    assert_eq!(
        app.transfers.persisted_tasks[&id_ext].state,
        TransferState::Running
    );
}

#[test]
fn trailing_progress_cannot_restart_completion_effects_or_regress_a_completed_task() {
    let mut app = mono_app();
    let mut done_task =
        TransferTask::new(Namespace::default(), TransferKind::Download, 1024, 1_000);
    let id_done = done_task.id;
    done_task.state = TransferState::Completed;
    done_task.updated_at_ms = 5_000;
    app.transfers
        .apply_tasks_loaded_at(vec![done_task], Instant::now());
    app.transfers.fx_completed = false;
    app.apply_engine_event(EngineEvent::TransferProgress(TaskProgressSnapshot {
        task_id: id_done,
        namespace: Namespace::default(),
        kind: TransferKind::Download,
        state: TransferState::Completed,
        bytes_done: 1024,
        total_bytes: 1024,
        chunks_done: 1,
        total_chunks: 1,
        bytes_per_sec: 0,
        eta_seconds: None,
        active_workers: 0,
        target_workers: 0,
        updated_at_ms: 5_000,
    }));
    assert!(
        !app.transfers.fx_completed,
        "trailing Completed progress for already-persisted Completed task must not re-arm fx"
    );
    assert!(
        !app.transfers.live_snapshots.contains_key(&id_done),
        "trailing Completed progress for already-settled task must not re-insert live_snapshot"
    );

    app.apply_engine_event(EngineEvent::TransferProgress(TaskProgressSnapshot {
        task_id: id_done,
        namespace: Namespace::default(),
        kind: TransferKind::Download,
        state: TransferState::Running,
        bytes_done: 512,
        total_bytes: 1024,
        chunks_done: 1,
        total_chunks: 2,
        bytes_per_sec: 512,
        eta_seconds: Some(1),
        active_workers: 1,
        target_workers: 1,
        updated_at_ms: 5_000,
    }));
    assert_eq!(
        app.transfers.persisted_tasks[&id_done].state,
        TransferState::Completed
    );
}

#[test]
fn same_time_progress_and_older_storage_polls_cannot_undo_a_pause() {
    let mut app = mono_app();
    let id_paused = TransferId::new();
    let running = EngineEvent::TransferProgress(TaskProgressSnapshot {
        task_id: id_paused,
        namespace: Namespace::default(),
        kind: TransferKind::Download,
        state: TransferState::Running,
        bytes_done: 500,
        total_bytes: 1000,
        chunks_done: 1,
        total_chunks: 2,
        bytes_per_sec: 100,
        eta_seconds: Some(5),
        active_workers: 1,
        target_workers: 2,
        updated_at_ms: 6_000,
    });
    app.apply_engine_event(running.clone());
    app.apply_engine_event(EngineEvent::TaskStateChanged {
        task_id: id_paused,
        from: Some(TransferState::Running),
        to: TransferState::Paused,
        reason: None,
        at_ms: 6_000,
    });
    // Same-ms TransferProgress(Running) must not undo Paused.
    app.apply_engine_event(running);
    assert_eq!(
        app.transfers.live_snapshots[&id_paused].state,
        TransferState::Paused
    );

    // Lagging SQLite poll (Running@5500, 100 bytes) must not rewind bytes or clobber persisted_tasks.
    let mut stale_row =
        TransferTask::new(Namespace::default(), TransferKind::Download, 1000, 5_500);
    stale_row.id = id_paused;
    stale_row.state = TransferState::Running;
    stale_row.bitmap.mark_range_done(0, 100);
    app.transfers
        .apply_tasks_loaded_at(vec![stale_row], Instant::now());
    assert_eq!(
        app.transfers.live_snapshots[&id_paused].state,
        TransferState::Paused
    );
    assert_eq!(app.transfers.live_snapshots[&id_paused].bytes_done, 500);
    assert_eq!(
        app.transfers.persisted_tasks[&id_paused].state,
        TransferState::Paused
    );
}

#[test]
fn stale_storage_poll_keeps_settled_queue_details_and_rate_baseline() {
    let mut app = mono_app();
    let now = Instant::now();
    let mut old = TransferTask::new(Namespace::default(), TransferKind::Download, 1000, 100);
    old.state = TransferState::Running;
    old.bitmap.mark_range_done(0, 100);
    let id = old.id;
    let mut newer = old.clone();
    newer.bitmap.mark_range_done(100, 400);
    newer.updated_at_ms = 200;
    app.transfers
        .apply_tasks_loaded_at(vec![newer.clone()], now);
    app.transfers
        .apply_tasks_loaded_at(vec![old.clone()], now + std::time::Duration::from_secs(1));
    assert_eq!(app.transfers.external_samples[&id], (500, now));
    newer.state = TransferState::Failed;
    newer.last_error = Some("write failed".into());
    newer.updated_at_ms = 300;
    app.transfers
        .apply_tasks_loaded_at(vec![newer], now + std::time::Duration::from_secs(2));
    app.transfers
        .apply_tasks_loaded_at(vec![old], now + std::time::Duration::from_secs(3));
    let row = &app.transfers.persisted_tasks[&id];
    assert_eq!(app.task_progress(row), (500, 1000));
    assert_eq!(row.last_error.as_deref(), Some("write failed"));
}

#[test]
fn late_running_progress_after_completed_preserves_completed_and_full_progress() {
    let mut app = mono_app();
    let id = TransferId::new();
    let ns = Namespace::default();
    app.apply_engine_event(EngineEvent::TaskAdded {
        task_id: id,
        namespace: ns.clone(),
        kind: TransferKind::Download,
        total_bytes: 1000,
        destination: None,
    });
    app.apply_engine_event(EngineEvent::TransferProgress(TaskProgressSnapshot {
        task_id: id,
        namespace: ns.clone(),
        kind: TransferKind::Download,
        state: TransferState::Running,
        bytes_done: 500,
        total_bytes: 1000,
        chunks_done: 5,
        total_chunks: 10,
        bytes_per_sec: 500,
        eta_seconds: Some(1),
        active_workers: 2,
        target_workers: 4,
        updated_at_ms: 100,
    }));
    app.apply_engine_event(EngineEvent::TaskStateChanged {
        task_id: id,
        from: Some(TransferState::Running),
        to: TransferState::Completed,
        reason: None,
        at_ms: 200,
    });

    // +1 ms late Running progress at 50% must not revert Completed or 100% progress.
    app.apply_engine_event(EngineEvent::TransferProgress(TaskProgressSnapshot {
        task_id: id,
        namespace: ns,
        kind: TransferKind::Download,
        state: TransferState::Running,
        bytes_done: 500,
        total_bytes: 1000,
        chunks_done: 5,
        total_chunks: 10,
        bytes_per_sec: 500,
        eta_seconds: Some(1),
        active_workers: 2,
        target_workers: 4,
        updated_at_ms: 201,
    }));

    let snap = &app.transfers.live_snapshots[&id];
    assert_eq!(snap.state, TransferState::Completed);
    assert_eq!(snap.bytes_done, 1000);
    assert_eq!(snap.total_bytes, 1000);
    assert_eq!(snap.bytes_per_sec, 0);
    assert_eq!(snap.active_workers, 0);
}

#[test]
fn a_newer_sqlite_row_can_restart_the_same_id_after_a_terminal_state() {
    for terminal in [TransferState::Completed, TransferState::Canceled] {
        let mut app = mono_app();
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 1024, 100);
        let id = task.id;
        task.state = terminal;
        let now = Instant::now();
        app.transfers.apply_tasks_loaded_at(vec![task.clone()], now);
        // Another process claims the deterministic transfer ID with --restart.
        task.state = TransferState::Running;
        task.updated_at_ms = 200;
        app.transfers
            .apply_tasks_loaded_at(vec![task], now + std::time::Duration::from_secs(1));
        assert_eq!(
            app.transfers.persisted_tasks[&id].state,
            TransferState::Running
        );
        assert_eq!(
            app.transfers.live_snapshots[&id].state,
            TransferState::Running
        );
    }
}

#[test]
fn a_restart_observed_live_or_during_resync_accepts_the_next_progress() {
    for previous in [
        None,
        Some(TransferState::Queued),
        Some(TransferState::Paused),
        Some(TransferState::Failed),
    ] {
        let resync = previous.is_none();
        let mut app = mono_app();
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 4096, 100);
        let id = task.id;
        task.state = TransferState::Completed;
        app.transfers
            .apply_tasks_loaded_at(vec![task], Instant::now());
        let mut progress = paused_progress(id, 200);
        progress.state = TransferState::Running;
        if resync {
            app.apply_worker_update(snapshot(progress.clone()));
        } else {
            app.apply_engine_event(EngineEvent::TaskAdded {
                task_id: id,
                namespace: Namespace::default(),
                kind: TransferKind::Download,
                total_bytes: 4096,
                destination: None,
            });
            app.apply_engine_event(EngineEvent::TaskStateChanged {
                task_id: id,
                from: previous,
                to: TransferState::Running,
                reason: None,
                at_ms: 200,
            });
        }
        progress.updated_at_ms = 201;
        progress.bytes_done = 1024;
        app.apply_engine_event(EngineEvent::TransferProgress(progress));
        assert_eq!(
            app.transfers.persisted_tasks[&id].state,
            TransferState::Running
        );
        assert_eq!(app.transfers.live_snapshots[&id].bytes_done, 1024);
    }
}

#[test]
fn a_missed_restart_already_paused_can_resume_after_resync() {
    for live in [false, true] {
        let mut app = mono_app();
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 4096, 100);
        let id = task.id;
        task.state = TransferState::Completed;
        app.transfers
            .apply_tasks_loaded_at(vec![task], Instant::now());
        if live {
            let mut old = paused_progress(id, 100);
            old.state = TransferState::Completed;
            app.transfers.live_snapshots.insert(id, old);
        }
        app.apply_worker_update(snapshot(paused_progress(id, 200)));
        assert_eq!(
            app.transfers.persisted_tasks[&id].state,
            TransferState::Paused
        );
        app.apply_engine_event(EngineEvent::TaskStateChanged {
            task_id: id,
            from: Some(TransferState::Paused),
            to: TransferState::Running,
            reason: None,
            at_ms: 201,
        });
        assert_eq!(
            app.transfers.persisted_tasks[&id].state,
            TransferState::Running
        );
        assert_eq!(
            app.transfers.live_snapshots[&id].state,
            TransferState::Running
        );
    }
}

#[test]
fn same_ms_claim_after_completed_does_not_revert_to_running() {
    let mut app = mono_app();
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 4096, 1000);
    let id = task.id;
    task.state = TransferState::Completed;
    app.transfers
        .apply_tasks_loaded_at(vec![task], Instant::now());

    app.apply_engine_event(EngineEvent::TaskStateChanged {
        task_id: id,
        from: Some(TransferState::Queued),
        to: TransferState::Running,
        reason: None,
        at_ms: 1000,
    });
    assert_eq!(
        app.transfers.persisted_tasks[&id].state,
        TransferState::Completed
    );

    app.apply_engine_event(EngineEvent::TaskStateChanged {
        task_id: id,
        from: Some(TransferState::Queued),
        to: TransferState::Running,
        reason: None,
        at_ms: 1001,
    });
    assert_eq!(
        app.transfers.persisted_tasks[&id].state,
        TransferState::Running
    );
}

#[test]
fn duplicate_terminal_state_change_is_ignored() {
    let mut app = mono_app();
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 4096, 1000);
    let id = task.id;
    task.state = TransferState::Completed;
    app.transfers
        .apply_tasks_loaded_at(vec![task], Instant::now());
    app.transfers.fx_completed = false;

    app.apply_engine_event(EngineEvent::TaskStateChanged {
        task_id: id,
        from: Some(TransferState::Running),
        to: TransferState::Completed,
        reason: None,
        at_ms: 1001,
    });
    assert_eq!(app.transfers.persisted_tasks[&id].updated_at_ms, 1000);
    assert!(!app.transfers.fx_completed);
}

#[test]
fn late_progress_after_paused_or_failed_does_not_revive_task() {
    for idle in [TransferState::Paused, TransferState::Failed] {
        let mut app = mono_app();
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 4096, 1000);
        let id = task.id;
        task.state = idle;
        app.transfers
            .apply_tasks_loaded_at(vec![task], Instant::now());
        let mut settled = paused_progress(id, 1000);
        settled.state = idle;
        app.transfers.live_snapshots.insert(id, settled);

        let mut late = paused_progress(id, 1001);
        late.state = TransferState::Running;
        late.bytes_done = 2048;
        app.apply_engine_event(EngineEvent::TransferProgress(late));

        assert_eq!(app.transfers.persisted_tasks[&id].state, idle);
        assert_eq!(app.transfers.live_snapshots[&id].state, idle);
        assert_eq!(app.transfers.live_snapshots[&id].updated_at_ms, 1000);
    }
}

#[test]
fn resync_after_a_missed_resume_accepts_following_progress() {
    for idle in [TransferState::Paused, TransferState::Failed] {
        let mut app = mono_app();
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 4096, 1000);
        let id = task.id;
        task.state = idle;
        app.transfers
            .apply_tasks_loaded_at(vec![task], Instant::now());

        let mut resumed = paused_progress(id, 1100);
        resumed.state = TransferState::Running;
        app.apply_worker_update(snapshot(resumed.clone()));
        assert_eq!(
            app.transfers.live_snapshots[&id].state,
            TransferState::Running
        );
        resumed.updated_at_ms = 1200;
        resumed.bytes_done = 2048;
        app.apply_engine_event(EngineEvent::TransferProgress(resumed));
        assert_eq!(app.transfers.live_snapshots[&id].bytes_done, 2048);
        assert_eq!(
            app.transfers.persisted_tasks[&id].state,
            TransferState::Running
        );
        assert_eq!(app.transfers.persisted_tasks[&id].updated_at_ms, 1200);
    }
}
