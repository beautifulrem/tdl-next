use super::*;

fn rate_limit_event(wait_seconds: u32, dc_id: i32) -> EngineEvent {
    EngineEvent::RateLimitWait {
        task_id: None,
        dc_id: Some(dc_id),
        peer_id: None,
        wait_seconds,
        premium: false,
        kind: tdl_engine::RateLimitKind::FloodWait,
        until_ms: 0,
    }
}

#[test]
fn slowmode_notices_identify_and_deduplicate_each_peer() {
    let mut state = InlineProgressState::default();
    let notice = |id| EngineEvent::RateLimitWait {
        task_id: None,
        dc_id: None,
        peer_id: Some(id),
        wait_seconds: 5,
        premium: false,
        kind: tdl_engine::RateLimitKind::SlowmodeWait,
        until_ms: 5000,
    };
    let first = state.apply_event(notice(7201), false).expect("first chat");
    assert!(first.text.contains("chat 7201"), "{}", first.text);
    assert!(state.apply_event(notice(7201), false).is_none());
    let next = state.apply_event(notice(7202), false).expect("second chat");
    assert!(next.text.contains("chat 7202"));
}

#[test]
fn zero_second_rate_limit_notices_are_suppressed() {
    let mut state = InlineProgressState::default();
    assert!(state.apply_event(rate_limit_event(0, 4), false).is_none());
    // ... but still visible in the debug diag line.
    let mut state = InlineProgressState::default();
    assert!(state.apply_event(rate_limit_event(0, 4), true).is_none());
    assert!(
        state
            .last_diag
            .as_deref()
            .is_some_and(|d| d.contains("rate-limit")),
        "debug diag must still record zero-second waits"
    );
}

#[test]
fn repeated_rate_limit_notices_coalesce_within_window() {
    let mut state = InlineProgressState::default();
    let first = state.apply_event(rate_limit_event(2, 4), false);
    assert!(first.is_some(), "first notice must print");
    for _ in 0..10 {
        assert!(
            state.apply_event(rate_limit_event(2, 4), false).is_none(),
            "repeats within 5s must be suppressed"
        );
    }
    // a different (dc, kind) pair is independent and still prints.
    let other = state.apply_event(rate_limit_event(2, 5), false);
    assert!(other.is_some(), "other DC must print its own notice");
}

#[test]
fn stale_terminal_state_events_do_not_emit_logs() {
    let mut state = InlineProgressState::default();
    let tid = TransferId::new();
    state.apply_event(
        EngineEvent::TaskAdded {
            task_id: tid,
            namespace: tdl_core::Namespace::default(),
            kind: tdl_core::TransferKind::Download,
            total_bytes: 4096,
            destination: Some(std::path::PathBuf::from("stale.bin")),
        },
        false,
    );
    state.apply_event(
        EngineEvent::TaskStateChanged {
            task_id: tid,
            from: Some(TransferState::Queued),
            to: TransferState::Running,
            reason: None,
            at_ms: 200,
        },
        false,
    );

    for to in [
        TransferState::Completed,
        TransferState::Failed,
        TransferState::Canceled,
    ] {
        assert!(
            state
                .apply_event(
                    EngineEvent::TaskStateChanged {
                        task_id: tid,
                        from: Some(TransferState::Running),
                        to,
                        reason: Some("stale".to_string()),
                        at_ms: 100,
                    },
                    false,
                )
                .is_none(),
            "stale {to:?} event must not emit a terminal log"
        );
        assert_eq!(state.tasks[&tid].state, TransferState::Running);
        assert_eq!(state.tasks[&tid].updated_at_ms, 200);
    }
}

#[test]
fn completed_unknown_size_task_logs_observed_bytes_not_zero() {
    let mut state = InlineProgressState::default();
    let tid = TransferId::new();
    state.apply_event(
        EngineEvent::TaskAdded {
            task_id: tid,
            namespace: tdl_core::Namespace::default(),
            kind: tdl_core::TransferKind::Download,
            total_bytes: 0,
            destination: Some(std::path::PathBuf::from("stream.bin")),
        },
        false,
    );
    state.apply_event(
        EngineEvent::TransferProgress(TaskProgressSnapshot {
            task_id: tid,
            namespace: tdl_core::Namespace::default(),
            kind: tdl_core::TransferKind::Download,
            state: TransferState::Running,
            bytes_done: 4096,
            total_bytes: 0,
            chunks_done: 1,
            total_chunks: 1,
            bytes_per_sec: 4096,
            eta_seconds: None,
            active_workers: 1,
            target_workers: 1,
            updated_at_ms: 100,
        }),
        false,
    );

    let log = state
        .apply_event(
            EngineEvent::TaskStateChanged {
                task_id: tid,
                from: Some(TransferState::Running),
                to: TransferState::Completed,
                reason: None,
                at_ms: 200,
            },
            false,
        )
        .expect("completed task must emit done log");
    assert_eq!(log.kind, LogKind::Done);
    assert_eq!(log.detail.as_deref(), Some("4.00 KB"));
    assert_eq!(state.tasks[&tid].total_bytes, 4096);

    // Stale snapshot (updated_at_ms=150 < 200) must not overwrite newer completed state,
    // while a non-Running snapshot clears stale speed/ETA and backfills unknown completed size.
    let tid_wait = TransferId::new();
    state.reconcile_snapshot(
        vec![
            TaskProgressSnapshot {
                task_id: tid,
                namespace: tdl_core::Namespace::default(),
                kind: tdl_core::TransferKind::Download,
                state: TransferState::Running,
                bytes_done: 1024,
                total_bytes: 0,
                chunks_done: 1,
                total_chunks: 1,
                bytes_per_sec: 1024,
                eta_seconds: Some(3),
                active_workers: 1,
                target_workers: 1,
                updated_at_ms: 150,
            },
            TaskProgressSnapshot {
                task_id: tid_wait,
                namespace: tdl_core::Namespace::default(),
                kind: tdl_core::TransferKind::Download,
                state: TransferState::WaitingRateLimit,
                bytes_done: 512,
                total_bytes: 2048,
                chunks_done: 1,
                total_chunks: 4,
                bytes_per_sec: 5000,
                eta_seconds: Some(9),
                active_workers: 2,
                target_workers: 2,
                updated_at_ms: 250,
            },
        ],
        DcPoolTelemetry::default(),
    );
    assert_eq!(state.tasks[&tid].state, TransferState::Completed);
    assert_eq!(state.tasks[&tid].total_bytes, 4096);
    assert_eq!(state.tasks[&tid_wait].bytes_per_sec, 0);
    assert_eq!(state.tasks[&tid_wait].eta_seconds, None);

    // Stale TransferProgress(Running) arriving after Completed must not regress state,
    // and final TransferProgress(Completed) with stale speed/eta is normalized.
    state.apply_event(
        EngineEvent::TransferProgress(TaskProgressSnapshot {
            task_id: tid,
            namespace: tdl_core::Namespace::default(),
            kind: tdl_core::TransferKind::Download,
            state: TransferState::Running,
            bytes_done: 2048,
            total_bytes: 0,
            chunks_done: 1,
            total_chunks: 2,
            bytes_per_sec: 4096,
            eta_seconds: Some(2),
            active_workers: 1,
            target_workers: 1,
            updated_at_ms: 199,
        }),
        false,
    );
    assert_eq!(state.tasks[&tid].state, TransferState::Completed);
    assert_eq!(state.tasks[&tid].total_bytes, 4096);

    state.apply_event(
        EngineEvent::TransferProgress(TaskProgressSnapshot {
            task_id: tid,
            namespace: tdl_core::Namespace::default(),
            kind: tdl_core::TransferKind::Download,
            state: TransferState::Completed,
            bytes_done: 4096,
            total_bytes: 0,
            chunks_done: 1,
            total_chunks: 1,
            bytes_per_sec: 8192,
            eta_seconds: Some(1),
            active_workers: 0,
            target_workers: 1,
            updated_at_ms: 210,
        }),
        false,
    );
    assert_eq!(state.tasks[&tid].state, TransferState::Completed);
    assert_eq!(state.tasks[&tid].total_bytes, 4096);
    assert_eq!(state.tasks[&tid].bytes_per_sec, 0);
    assert_eq!(state.tasks[&tid].eta_seconds, None);

    // Same-ms Running TransferProgress must neither regress Completed nor overwrite last_diag.
    state.last_diag = Some("fresh-diag".to_string());
    state.apply_event(
        EngineEvent::TransferProgress(TaskProgressSnapshot {
            task_id: tid,
            namespace: tdl_core::Namespace::default(),
            kind: tdl_core::TransferKind::Download,
            state: TransferState::Running,
            bytes_done: 1024,
            total_bytes: 4096,
            chunks_done: 1,
            total_chunks: 4,
            bytes_per_sec: 9999,
            eta_seconds: Some(4),
            active_workers: 2,
            target_workers: 2,
            updated_at_ms: 210,
        }),
        true,
    );
    assert_eq!(state.tasks[&tid].state, TransferState::Completed);
    assert_eq!(state.last_diag.as_deref(), Some("fresh-diag"));
}

#[test]
fn same_ms_progress_cannot_resume_a_settled_task_but_a_snapshot_can() {
    let mut state = InlineProgressState::default();
    for (prior, after_snapshot) in [
        (TransferState::Paused, TransferState::Running),
        (TransferState::Failed, TransferState::Running),
        (TransferState::Completed, TransferState::Completed),
        (TransferState::Canceled, TransferState::Canceled),
    ] {
        let id = TransferId::new();
        let mut snap = TaskProgressSnapshot::queued(
            id,
            tdl_core::Namespace::default(),
            tdl_core::TransferKind::Download,
            4096,
            100,
        );
        snap.state = prior;
        state.reconcile_snapshot(vec![snap.clone()], DcPoolTelemetry::default());
        snap.state = TransferState::Running;
        state.apply_event(EngineEvent::TransferProgress(snap.clone()), false);
        assert_eq!(state.tasks[&id].state, prior);
        state.reconcile_snapshot(vec![snap], DcPoolTelemetry::default());
        assert_eq!(state.tasks[&id].state, after_snapshot);
    }
}

#[test]
fn inline_resync_drops_evicted_live_rows_but_keeps_logged_totals() {
    let mut state = InlineProgressState::default();
    let mut done = TaskProgressSnapshot::queued(
        TransferId::new(),
        tdl_core::Namespace::default(),
        tdl_core::TransferKind::Download,
        1024,
        1,
    );
    done.state = TransferState::Completed;
    let mut evicted = done.clone();
    evicted.task_id = TransferId::new();
    evicted.state = TransferState::Running;
    evicted.bytes_per_sec = 512;
    let mut queued = evicted.clone();
    queued.state = TransferState::Queued;
    queued.task_id = TransferId::new();
    state.labels.insert(evicted.task_id, "gone".into());
    state.total_added = 3;
    state.reconcile_snapshot(
        vec![done.clone(), evicted, queued],
        DcPoolTelemetry::default(),
    );
    state.reconcile_snapshot(Vec::new(), DcPoolTelemetry::default());
    assert_eq!(state.tasks.len(), 1);
    assert_eq!(state.total_added, 1);
    assert_eq!(state.tasks[&done.task_id].bytes_done, 1024);
    assert!(state.labels.is_empty());
    state.replace_snapshot(Vec::new(), DcPoolTelemetry::default());
    assert!(state.tasks.is_empty());
}

#[test]
fn resync_drops_evicted_tasks_and_preserves_newer_state() {
    let mut state = InlineProgressState::default();
    let mut old = TaskProgressSnapshot::queued(
        TransferId::new(),
        tdl_core::Namespace::default(),
        tdl_core::TransferKind::Download,
        10,
        1,
    );
    old.state = TransferState::Running;
    let mut active = old.clone();
    active.task_id = TransferId::new();
    active.updated_at_ms = 5;
    active.bytes_done = 6;
    state.labels.insert(old.task_id, "old".into());
    state.reconcile_snapshot(
        vec![old.clone(), active.clone()],
        DcPoolTelemetry::default(),
    );
    let mut stale = active.clone();
    stale.updated_at_ms = 4;
    stale.bytes_done = 1;
    state.replace_snapshot(vec![stale], DcPoolTelemetry::default());
    assert_eq!(state.tasks.len(), 1);
    assert!(!state.labels.contains_key(&old.task_id));
    assert_eq!(state.tasks[&active.task_id].bytes_done, 6);
}
