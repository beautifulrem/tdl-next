use super::*;

fn sample_progress(task_id: TransferId, bytes_done: u64) -> TaskProgressSnapshot {
    TaskProgressSnapshot {
        task_id,
        namespace: Namespace::default(),
        kind: TransferKind::Download,
        state: TransferState::Running,
        bytes_done,
        total_bytes: 1000,
        chunks_done: bytes_done / 100,
        total_chunks: 10,
        bytes_per_sec: 1000,
        eta_seconds: Some(1),
        active_workers: 2,
        target_workers: 4,
        updated_at_ms: bytes_done as i64,
    }
}

#[test]
fn snapshots_match_waiting_and_completed_states_even_with_delayed_progress() {
    let bus = EngineEventBus::new(16, Duration::ZERO);
    let task_id = TransferId::new();
    let mut progress = sample_progress(task_id, 400);
    progress.total_bytes = 0;
    bus.emit_progress(progress.clone(), true);
    let change = |from, to, at_ms| {
        bus.emit(EngineEvent::TaskStateChanged {
            task_id,
            from: Some(from),
            to,
            reason: None,
            at_ms,
        })
    };
    use TransferState::{Completed, Running, WaitingRateLimit};
    change(Running, WaitingRateLimit, 405);
    let waiting = &bus.task_snapshots()[0];
    assert_eq!((waiting.active_workers, waiting.target_workers), (0, 4));
    assert_eq!((waiting.bytes_per_sec, waiting.eta_seconds), (0, None));

    change(WaitingRateLimit, Running, 410);
    change(Running, Completed, 420);
    assert_eq!(bus.task_snapshots()[0].total_bytes, 400);
    // The final progress sample was taken before publication and the state commit.
    progress.state = Completed;
    progress.updated_at_ms = 415;
    let mut rx = bus.subscribe();
    bus.emit_progress(progress, true);
    let done = &bus.task_snapshots()[0];
    assert_eq!((done.total_bytes, done.updated_at_ms), (400, 420));
    assert_eq!((done.bytes_per_sec, done.target_workers), (0, 0));
    assert!(matches!(rx.try_recv(), Ok(EngineEvent::TransferProgress(s)) if s == *done));

    bus.emit_progress(sample_progress(task_id, 420), true);
    assert_eq!(bus.task_snapshots()[0], *done);
}

#[test]
fn resumed_claim_announces_verified_bytes_before_the_first_worker_update() {
    let bus = EngineEventBus::new(16, Duration::from_secs(60));
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    task.state = TransferState::Running;
    task.bitmap.mark_range_done(0, 4096);
    for previous in [TransferState::Paused, TransferState::Failed] {
        let mut rx = bus.subscribe();
        bus.publish_attempt(&task, Some(previous), 8192, None, None);
        bus.emit(EngineEvent::TaskStateChanged {
            task_id: task.id,
            from: Some(TransferState::Running),
            to: TransferState::Failed,
            reason: None,
            at_ms: task.updated_at_ms + 1,
        });
        assert!(matches!(rx.try_recv(), Ok(EngineEvent::TaskAdded { .. })));
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineEvent::TaskStateChanged {
                to: TransferState::Running,
                ..
            })
        ));
        assert!(matches!(rx.try_recv(), Ok(EngineEvent::TransferProgress(p))
            if p.bytes_done == 4096 && p.total_bytes == 8192 && p.active_workers == 0));
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineEvent::TaskStateChanged {
                to: TransferState::Failed,
                ..
            })
        ));
        task.updated_at_ms += 2;
    }
}

#[test]
fn flushes_coalesced_progress_before_failure() {
    let bus = EngineEventBus::new(16, Duration::from_secs(60));
    let mut rx = bus.subscribe();
    let id = TransferId::new();
    bus.emit_progress(sample_progress(id, 100), true);
    let _ = rx.try_recv().expect("resume");
    bus.emit_progress(sample_progress(id, 200), false);
    assert!(rx.try_recv().is_err());
    bus.emit(EngineEvent::TaskStateChanged {
        task_id: id,
        from: Some(TransferState::Running),
        to: TransferState::Failed,
        at_ms: 201,
        reason: None,
    });
    assert!(matches!(
        rx.try_recv(),
        Ok(EngineEvent::TransferProgress(p)) if p.bytes_done == 200 && p.chunks_done == 2
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(EngineEvent::TaskStateChanged {
            to: TransferState::Failed,
            ..
        })
    ));
    assert!(rx.try_recv().is_err());
}

#[test]
fn coalesces_progress_and_recovers_via_snapshot_on_lag() {
    let bus = EngineEventBus::new(16, Duration::from_secs(10));
    let mut rx = bus.subscribe();
    let tid = TransferId::new();

    // First emit goes through; second within interval is coalesced; forced goes through.
    bus.emit_progress(sample_progress(tid, 100), false);
    bus.emit_progress(sample_progress(tid, 200), false);
    bus.emit_progress(sample_progress(tid, 300), true);

    let ev1 = rx.try_recv().expect("first progress");
    let ev2 = rx.try_recv().expect("forced progress");
    assert!(rx.try_recv().is_err(), "intermediate should be coalesced");
    assert!(matches!(
        ev1,
        EngineEvent::TransferProgress(ref p) if p.bytes_done == 100
    ));
    assert!(matches!(
        ev2,
        EngineEvent::TransferProgress(ref p) if p.bytes_done == 300
    ));

    // Flood channel > capacity (16) to verify lag + snapshot recovery.
    for i in 0..40 {
        bus.emit(EngineEvent::LogNotice {
            level: NoticeLevel::Info,
            task_id: Some(tid),
            message: format!("msg {i}"),
        });
    }
    assert!(matches!(
        rx.try_recv(),
        Err(broadcast::error::TryRecvError::Lagged(_))
    ));
    let snaps = bus.task_snapshots();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].bytes_done, 300);
}

#[test]
fn caps_finished_snapshots_fifo_while_preserving_active_and_pruning_failed() {
    let bus = EngineEventBus::new(16, Duration::from_secs(60));
    let active_id = TransferId::new();
    bus.emit_progress(sample_progress(active_id, 50), false);

    let failed_id = TransferId::new();
    bus.emit_progress(sample_progress(failed_id, 10), false);
    let last_sent = |id: TransferId| {
        bus.lock_tasks()
            .entries
            .get(&id)
            .and_then(|cached| cached.last_sent)
    };
    assert!(last_sent(failed_id).is_some());
    bus.emit(EngineEvent::TaskStateChanged {
        task_id: failed_id,
        from: Some(TransferState::Running),
        to: TransferState::Failed,
        reason: Some("io err".into()),
        at_ms: 99,
    });
    assert!(
        last_sent(failed_id).is_none(),
        "Failed transition must clear the last progress send time"
    );

    let mut first_completed = None;
    for i in 0..(MAX_IDLE_TASK_SNAPSHOTS + 20) {
        let tid = TransferId::new();
        if i == 0 {
            first_completed = Some(tid);
        }
        let mut snap = sample_progress(tid, 1000);
        snap.state = TransferState::Completed;
        snap.updated_at_ms = 100 + i as i64;
        bus.emit_progress(snap, true);
    }

    let snaps = bus.task_snapshots();
    assert_eq!(snaps.len(), 1 + MAX_IDLE_TASK_SNAPSHOTS);
    assert!(snaps.iter().any(|s| s.task_id == active_id));
    assert!(!snaps.iter().any(|s| s.task_id == failed_id));
    assert!(
        !snaps.iter().any(|s| Some(s.task_id) == first_completed),
        "oldest finished snapshot must be FIFO-evicted"
    );
}

#[test]
fn caps_paused_snapshots_and_keeps_a_resumed_one() {
    let bus = EngineEventBus::new(16, Duration::from_secs(60));
    let pause = |task_id: TransferId, at_ms: i64| {
        bus.emit(EngineEvent::TaskStateChanged {
            task_id,
            from: Some(TransferState::Running),
            to: TransferState::Paused,
            reason: Some("paused".into()),
            at_ms,
        });
    };

    let resumed_id = TransferId::new();
    bus.emit_progress(sample_progress(resumed_id, 10), false);
    pause(resumed_id, 11);
    bus.emit(EngineEvent::TaskStateChanged {
        task_id: resumed_id,
        from: Some(TransferState::Paused),
        to: TransferState::Queued,
        reason: None,
        at_ms: 12,
    });

    let mut first_paused = None;
    for i in 0..(MAX_IDLE_TASK_SNAPSHOTS + 20) {
        let tid = TransferId::new();
        first_paused.get_or_insert(tid);
        bus.emit_progress(sample_progress(tid, 10), false);
        pause(tid, 100 + i as i64);
    }

    let snaps = bus.task_snapshots();
    assert_eq!(snaps.len(), 1 + MAX_IDLE_TASK_SNAPSHOTS);
    assert!(snaps.iter().any(|s| s.task_id == resumed_id));
    assert!(
        !snaps.iter().any(|s| Some(s.task_id) == first_paused),
        "oldest paused snapshot must be FIFO-evicted"
    );
}

#[test]
fn duplicate_task_added_preserves_idle_eviction_tracking() {
    let bus = EngineEventBus::new(16, Duration::from_secs(60));
    let paused_id = TransferId::new();
    bus.emit_progress(sample_progress(paused_id, 10), false);
    bus.emit(EngineEvent::TaskStateChanged {
        task_id: paused_id,
        from: Some(TransferState::Running),
        to: TransferState::Paused,
        reason: Some("paused".into()),
        at_ms: 11,
    });

    // A duplicate TaskAdded on an already-idle entry must not drop it from `idle_order`.
    bus.emit(EngineEvent::TaskAdded {
        task_id: paused_id,
        namespace: Namespace::default(),
        kind: TransferKind::Download,
        total_bytes: 1000,
        destination: None,
    });

    for i in 0..(MAX_IDLE_TASK_SNAPSHOTS + 5) {
        let tid = TransferId::new();
        let mut snap = sample_progress(tid, 1000);
        snap.state = TransferState::Completed;
        snap.updated_at_ms = 100 + i as i64;
        bus.emit_progress(snap, true);
    }

    let snaps = bus.task_snapshots();
    assert_eq!(snaps.len(), MAX_IDLE_TASK_SNAPSHOTS);
    assert!(
        !snaps.iter().any(|s| s.task_id == paused_id),
        "idle entry must remain eligible for FIFO eviction after duplicate TaskAdded"
    );
}

#[cfg(unix)]
#[test]
fn task_added_serializes_non_utf8_unix_destination() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let ev = EngineEvent::TaskAdded {
        task_id: TransferId::new(),
        namespace: Namespace::default(),
        kind: TransferKind::Download,
        total_bytes: 128,
        destination: Some(PathBuf::from(OsString::from_vec(
            b"/tmp/tdln_\xff/file.bin".to_vec(),
        ))),
    };
    let json = serde_json::to_string(&ev).expect("non-UTF-8 destination must serialize");
    assert!(json.contains("file.bin"), "json={json}");
}

#[test]
fn terminal_events_are_final_within_an_attempt_but_a_restart_is_visible() {
    use TransferState::{Canceled, Completed, Failed, Paused, Queued, Running};
    use TransferUpdateKind::{Claim, Progress, Snapshot, StateChange};

    for terminal in [Completed, Canceled] {
        for time in [99, 100, 101] {
            for incoming in [Running, Failed, Paused, Queued, Completed, Canceled] {
                assert_eq!(
                    is_stale_transfer_update(100, terminal, time, incoming, Progress),
                    time < 100 || terminal != incoming,
                    "{terminal:?} -> {incoming:?} at {time} (Progress)"
                );
                assert!(
                    is_stale_transfer_update(100, terminal, time, incoming, StateChange),
                    "{terminal:?} -> {incoming:?} at {time} (StateChange)"
                );
            }
        }
        assert!(is_stale_transfer_update(100, terminal, 99, Running, Claim));
        assert!(is_stale_transfer_update(100, terminal, 100, Running, Claim));
        assert!(!is_stale_transfer_update(
            100, terminal, 101, Running, Claim
        ));
        assert!(is_stale_transfer_update(
            100, terminal, 100, Running, Snapshot
        ));
        assert!(!is_stale_transfer_update(
            100, terminal, 101, Running, Snapshot
        ));
    }
    for old in [Paused, Failed] {
        assert!(is_stale_transfer_update(100, old, 100, Running, Progress));
        assert!(is_stale_transfer_update(100, old, 101, Running, Progress));
        assert!(!is_stale_transfer_update(
            100,
            old,
            100,
            Running,
            StateChange
        ));
        assert!(!is_stale_transfer_update(100, old, 100, Running, Claim));
        assert!(!is_stale_transfer_update(100, old, 101, Queued, Snapshot));
    }
    assert!(is_stale_transfer_update(
        100,
        Failed,
        100,
        Failed,
        StateChange
    ));
    assert!(is_stale_transfer_update(
        100,
        Failed,
        101,
        Failed,
        StateChange
    ));
    assert!(!is_stale_transfer_update(
        100, Failed, 101, Failed, Progress
    ));
}

#[test]
fn event_bus_rejects_late_progress_and_state_changes_after_completed() {
    let bus = EngineEventBus::new(16, Duration::ZERO);
    let task_id = TransferId::new();
    bus.emit_progress(sample_progress(task_id, 500), true);
    bus.emit(EngineEvent::TaskStateChanged {
        task_id,
        from: Some(TransferState::Running),
        to: TransferState::Completed,
        reason: None,
        at_ms: 600,
    });

    let completed = bus.task_snapshots()[0].clone();
    assert_eq!(completed.state, TransferState::Completed);
    assert_eq!(completed.bytes_done, 1000);
    assert_eq!(completed.total_bytes, 1000);
    assert_eq!(completed.updated_at_ms, 600);

    let mut rx = bus.subscribe();

    // A +1 ms late Running progress update must be dropped without mutating cache or broadcasting.
    let mut late_progress = sample_progress(task_id, 500);
    late_progress.updated_at_ms = 601;
    bus.emit_progress(late_progress, true);
    assert!(rx.try_recv().is_err());
    assert_eq!(bus.task_snapshots()[0], completed);

    // Late non-Completed state changes (+1 ms and equal ms) must also be dropped.
    for (to, at_ms) in [
        (TransferState::Running, 601),
        (TransferState::Failed, 601),
        (TransferState::Canceled, 600),
    ] {
        bus.emit(EngineEvent::TaskStateChanged {
            task_id,
            from: Some(TransferState::Running),
            to,
            reason: Some("late".into()),
            at_ms,
        });
        assert!(
            rx.try_recv().is_err(),
            "late {to:?} state change after Completed must not broadcast"
        );
        assert_eq!(bus.task_snapshots()[0], completed);
    }
}

#[test]
fn committed_transition_after_clock_rollback_flushes_pending_progress() {
    for to in [TransferState::Paused, TransferState::Canceled] {
        let bus = EngineEventBus::new(16, Duration::from_secs(60));
        let id = TransferId::new();
        bus.emit_progress(sample_progress(id, 400), false);
        bus.emit_progress(sample_progress(id, 500), false);
        let mut rx = bus.subscribe();
        bus.emit_committed_transition(id, TransferState::Running, to, None, 300, None);

        let latest = &bus.task_snapshots()[0];
        assert_eq!(
            (latest.state, latest.updated_at_ms, latest.bytes_done),
            (to, 500, 500)
        );
        assert!(
            matches!(rx.try_recv(), Ok(EngineEvent::TransferProgress(s)) if s.bytes_done == 500)
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineEvent::TaskStateChanged { to: state, at_ms: 500, .. }) if state == to
        ));
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn committed_restart_after_clock_rollback_keeps_the_event_timeline() {
    use TransferState::{Completed, Queued, Running};
    let bus = EngineEventBus::new(16, Duration::ZERO);
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 1000, 400);
    task.state = Running;
    let id = task.id;
    bus.emit_progress(sample_progress(id, 500), true);
    let commit_ms = bus.transition_time(id, 300);
    assert_eq!(commit_ms, 500);
    bus.emit_committed_transition(id, Running, Completed, None, commit_ms, None);
    let mut final_sample = sample_progress(id, 1000);
    final_sample.state = Completed;
    bus.emit_progress(final_sample, true);
    assert_eq!(bus.task_snapshots()[0].updated_at_ms, commit_ms);
    let mut rx = bus.subscribe();
    bus.publish_attempt(&task, Some(Queued), 1000, None, None);
    assert!(matches!(rx.try_recv(), Ok(EngineEvent::TaskAdded { .. })));
    let started = bus.task_snapshots()[0].updated_at_ms;
    assert!(started > 500, "a resync must distinguish this attempt");
    assert!(
        matches!(rx.try_recv(), Ok(EngineEvent::TaskStateChanged { to: Running, at_ms, .. }) if at_ms == started)
    );
    assert!(
        matches!(rx.try_recv(), Ok(EngineEvent::TransferProgress(s)) if s.updated_at_ms == started && s.bytes_done == 0)
    );
    bus.emit_progress(sample_progress(id, 410), true);
    assert!(
        matches!(rx.try_recv(), Ok(EngineEvent::TransferProgress(s)) if s.updated_at_ms >= started && s.bytes_done == 410)
    );
    assert!(bus.task_snapshots()[0].updated_at_ms >= started);
}

#[test]
fn committed_payload_reset_survives_clock_rollback_without_promoting_late_samples() {
    let bus = EngineEventBus::new(16, Duration::ZERO);
    let id = TransferId::new();
    bus.emit_progress(sample_progress(id, 500), true);
    let mut rx = bus.subscribe();
    bus.emit_progress(sample_progress(id, 100), false);
    assert!(rx.try_recv().is_err());
    let mut reset = sample_progress(id, 0);
    reset.updated_at_ms = 300;
    reset.total_bytes = 900;
    bus.emit_payload_reset(reset, None);
    assert!(matches!(
        rx.try_recv(),
        Ok(EngineEvent::TransferProgress(s)) if s.updated_at_ms == 500 && s.bytes_done == 0 && s.total_bytes == 900
    ));
    let mut next = sample_progress(id, 50);
    next.total_bytes = 900;
    bus.emit_progress(next, false);
    assert_eq!(bus.task_snapshots()[0].bytes_done, 50);
}

#[test]
fn a_canceled_workers_committed_wait_cannot_pause_a_successor() {
    use TransferState::{Queued, Running, WaitingRateLimit};
    let bus = EngineEventBus::new(16, Duration::ZERO);
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Upload, 1000, 600);
    task.state = Running;
    let old = crate::CancelToken::new();
    // The old worker already received its write receipt, but did not publish it yet.
    old.cancel();
    bus.publish_attempt(&task, Some(Queued), 1000, None, None);
    let mut rx = bus.subscribe();
    bus.emit_committed_transition(task.id, Running, WaitingRateLimit, None, 500, Some(&old));
    assert!(rx.try_recv().is_err());
    assert_eq!(bus.task_snapshots()[0].state, Running);

    // An active worker is still authoritative even after a wall-clock rollback.
    let active = crate::CancelToken::new();
    bus.emit_committed_transition(task.id, Running, WaitingRateLimit, None, 500, Some(&active));
    assert!(matches!(
        rx.try_recv(),
        Ok(EngineEvent::TaskStateChanged {
            to: WaitingRateLimit,
            at_ms: 600,
            ..
        })
    ));
    assert_eq!(bus.task_snapshots()[0].state, WaitingRateLimit);
}

#[test]
fn a_canceled_workers_late_sample_cannot_advance_a_successor() {
    let bus = EngineEventBus::new(16, Duration::ZERO);
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Upload, 1000, 600);
    task.state = TransferState::Running;
    let old = crate::CancelToken::new();
    let mut late = sample_progress(task.id, 500);
    late.kind = TransferKind::Upload;
    old.cancel();
    bus.publish_attempt(&task, Some(TransferState::Queued), 1000, None, None);
    let mut rx = bus.subscribe();
    bus.emit_worker_progress(late.clone(), &old);
    assert!(rx.try_recv().is_err());
    assert_eq!(bus.task_snapshots()[0].bytes_done, 0);
    bus.emit_worker_progress(late, &crate::CancelToken::new());
    assert!(
        matches!(rx.try_recv(), Ok(EngineEvent::TransferProgress(s)) if s.bytes_done == 500 && s.updated_at_ms == 600)
    );
}

#[test]
fn event_bus_drops_duplicate_finished_state_changes() {
    for finished in [
        TransferState::Completed,
        TransferState::Canceled,
        TransferState::Failed,
    ] {
        let bus = EngineEventBus::new(16, Duration::ZERO);
        let task_id = TransferId::new();
        bus.emit_progress(sample_progress(task_id, 500), true);
        bus.emit(EngineEvent::TaskStateChanged {
            task_id,
            from: Some(TransferState::Running),
            to: finished,
            reason: None,
            at_ms: 600,
        });
        let settled = bus.task_snapshots()[0].clone();
        let mut rx = bus.subscribe();

        for at_ms in [600, 601] {
            bus.emit(EngineEvent::TaskStateChanged {
                task_id,
                from: Some(TransferState::Running),
                to: finished,
                reason: Some("duplicate".into()),
                at_ms,
            });
            assert!(
                rx.try_recv().is_err(),
                "duplicate {finished:?} at {at_ms} must not broadcast"
            );
            assert_eq!(bus.task_snapshots()[0], settled);
        }
    }
}

#[test]
fn a_canceled_workers_payload_reset_cannot_zero_a_successor() {
    let bus = EngineEventBus::new(16, Duration::ZERO);
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 1000, 600);
    task.state = TransferState::Running;
    let old = crate::CancelToken::new();
    old.cancel();
    bus.publish_attempt(&task, Some(TransferState::Queued), 1000, None, None);
    let mut progressed = sample_progress(task.id, 500);
    progressed.updated_at_ms = 650;
    bus.emit_progress(progressed, true);
    let mut rx = bus.subscribe();

    let mut stale_reset = sample_progress(task.id, 0);
    stale_reset.updated_at_ms = 660;
    stale_reset.total_bytes = 900;
    bus.emit_payload_reset(stale_reset.clone(), Some(&old));
    assert!(rx.try_recv().is_err());
    assert_eq!(bus.task_snapshots()[0].bytes_done, 500);

    let active = crate::CancelToken::new();
    bus.emit_payload_reset(stale_reset, Some(&active));
    assert!(matches!(
        rx.try_recv(),
        Ok(EngineEvent::TransferProgress(s)) if s.bytes_done == 0 && s.total_bytes == 900
    ));
}

#[test]
fn event_bus_drops_late_progress_after_paused_or_failed() {
    for idle in [TransferState::Paused, TransferState::Failed] {
        let bus = EngineEventBus::new(16, Duration::ZERO);
        let task_id = TransferId::new();
        bus.emit_progress(sample_progress(task_id, 500), true);
        bus.emit(EngineEvent::TaskStateChanged {
            task_id,
            from: Some(TransferState::Running),
            to: idle,
            reason: None,
            at_ms: 600,
        });
        let settled = bus.task_snapshots()[0].clone();
        let mut rx = bus.subscribe();

        let mut late = sample_progress(task_id, 550);
        late.updated_at_ms = 601;
        bus.emit_progress(late, true);
        assert!(
            rx.try_recv().is_err(),
            "+1 ms progress after {idle:?} must not broadcast"
        );
        assert_eq!(bus.task_snapshots()[0], settled);
    }
}

#[test]
fn owner_reconciles_a_committed_reset_and_resume_missed_by_canceled_workers() {
    use TransferState::{Paused, Running, WaitingRateLimit};

    for dropped in [false, true] {
        let bus = EngineEventBus::new(16, Duration::from_secs(60));
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 1000, 300);
        task.state = Running;
        let id = task.id;
        bus.emit_progress(sample_progress(id, 800), true);
        bus.emit_committed_transition(id, Running, WaitingRateLimit, None, 900, None);
        let mut rx = bus.subscribe();
        let worker = crate::CancelToken::new();
        worker.cancel();
        bus.emit_committed_transition(id, WaitingRateLimit, Running, None, 300, Some(&worker));
        bus.emit_payload_reset(sample_progress(id, 0), Some(&worker));
        assert!(rx.try_recv().is_err());

        // A normally interrupted runner still has a final sample. Cleanup
        // after dropping the future has only the committed SQLite row.
        let latest = (!dropped).then(|| sample_progress(id, 0));
        bus.reconcile_interrupted(&task, latest, 4096, ChunkAlign::Standard4KiB);
        bus.emit_committed_transition(id, Running, Paused, None, 310, None);
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineEvent::TaskStateChanged {
                from: Some(WaitingRateLimit),
                to: Running,
                at_ms: 900,
                ..
            })
        ));
        assert!(matches!(rx.try_recv(), Ok(EngineEvent::TransferProgress(p))
            if p.bytes_done == 0 && p.chunks_done == 0 && p.state == Running && p.updated_at_ms == 900));
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineEvent::TaskStateChanged { to: Paused, .. })
        ));
        assert!(rx.try_recv().is_err());
        let row = &bus.task_snapshots()[0];
        assert_eq!((row.state, row.bytes_done, row.chunks_done), (Paused, 0, 0));
    }
}

#[test]
fn interrupted_stream_keeps_its_uncheckpointed_offset_only_for_the_same_payload() {
    let media = |id, size| tdl_core::MediaDescriptor {
        location: tdl_protocol::FileLocation::Document {
            dc_id: 1,
            id,
            access_hash: 2,
            file_reference: vec![1],
            thumb_size: None,
        },
        size,
        file_name: None,
        mime_type: None,
        origin: tdl_core::OriginRef::Unknown,
    };
    for (published, size) in [(None, None), (Some(1000), Some(1000)), (None, Some(1000))] {
        let bus = EngineEventBus::new(16, Duration::ZERO);
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 0, 300);
        task.state = TransferState::Running;
        let original = media(123, None);
        let key = StreamPayload::new(&original.location);
        let mut stream = sample_progress(task.id, 500);
        stream.total_bytes = published.unwrap_or_default();
        stream.eta_seconds = published.map(|_| 1);
        bus.emit_stream_progress(stream.clone(), &key, true, false);
        let mut refreshed = media(123, size);
        refreshed.location = original.location.with_file_reference(vec![2]);
        task.media = Some(refreshed);
        bus.reconcile_interrupted(&task, None, 4096, ChunkAlign::Standard4KiB);
        // A size update can commit just before its event is lost.
        stream.total_bytes = size.unwrap_or_default();
        assert_eq!(bus.task_snapshots(), vec![stream]);

        // The replacement committed, but its worker was dropped before the
        // reset event. The same advertised length must not keep stale bytes.
        task.media = Some(media(456, size));
        bus.reconcile_interrupted(&task, None, 4096, ChunkAlign::Standard4KiB);
        let row = &bus.task_snapshots()[0];
        assert_eq!((row.bytes_done, row.chunks_done), (0, 0));
        assert_eq!(row.total_bytes, size.unwrap_or_default());
    }
}

#[test]
fn interrupted_zero_byte_reset_recomputes_total_chunks_for_resumed_and_fresh_tasks() {
    for dropped in [false, true] {
        // Same-length and shorter replacements, a fresh plan, and an
        // unaligned final chunk just past the 1 MiB boundary.
        for (initial_bytes, old_chunks, total, planned) in [
            (8_192, 2, 16_384, 4),
            (8_192, 2, 12_288, 3),
            (0, 4, 16_384, 4),
            (8_192, 2, 1_048_577, 257),
            (
                0,
                1,
                4096 * tdl_protocol::MAX_PLANNED_CHUNKS as u64,
                tdl_protocol::MAX_PLANNED_CHUNKS as u64,
            ),
            (0, 1, 4096 * tdl_protocol::MAX_PLANNED_CHUNKS as u64 + 1, 0),
        ] {
            let bus = EngineEventBus::new(16, Duration::ZERO);
            let mut task =
                TransferTask::new(Namespace::default(), TransferKind::Download, total, 300);
            task.state = TransferState::Running;
            let mut sample = sample_progress(task.id, initial_bytes);
            sample.total_bytes = 16_384;
            sample.chunks_done = 0;
            sample.total_chunks = old_chunks;
            bus.emit_progress(sample.clone(), true);
            let mut rx = bus.subscribe();

            // An ordinary worker sample includes the committed byte count
            // but can still carry the old plan. Dropping it leaves no sample.
            sample.bytes_done = 0;
            bus.reconcile_interrupted(
                &task,
                (!dropped).then_some(sample),
                4096,
                ChunkAlign::Standard4KiB,
            );
            let row = &bus.task_snapshots()[0];
            assert_eq!(
                (row.bytes_done, row.chunks_done, row.total_chunks),
                (0, 0, planned)
            );
            assert_eq!(
                (row.total_bytes, row.bytes_per_sec, row.eta_seconds),
                (total, 0, None)
            );
            assert!(matches!(rx.try_recv(), Ok(EngineEvent::TransferProgress(p)) if &p == row));
        }
    }
}

#[test]
fn interrupted_download_preserves_nonempty_attempt_counters() {
    let bus = EngineEventBus::new(16, Duration::ZERO);
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 16_384, 300);
    task.state = TransferState::Running;
    task.bitmap.mark_range_done(0, 8_192);
    let mut sample = sample_progress(task.id, 8_192);
    sample.total_bytes = 16_384;
    sample.chunks_done = 1;
    sample.total_chunks = 2;
    bus.emit_progress(sample.clone(), true);
    bus.reconcile_interrupted(&task, Some(sample.clone()), 4096, ChunkAlign::Standard4KiB);
    assert_eq!(bus.task_snapshots(), vec![sample]);
}

#[test]
fn interrupted_download_includes_chunks_committed_after_the_last_sample() {
    for dropped in [false, true] {
        for (resumed, total_chunks) in [(0, 3), (4096, 2)] {
            let bus = EngineEventBus::new(16, Duration::from_secs(60));
            let mut task =
                TransferTask::new(Namespace::default(), TransferKind::Download, 12_288, 1);
            task.state = TransferState::Running;
            task.bitmap.mark_range_done(0, 8192);

            let mut sample = sample_progress(task.id, 4096);
            sample.total_bytes = 12_288;
            sample.total_chunks = total_chunks;
            sample.chunks_done = u64::from(resumed == 0);
            bus.emit_progress(sample.clone(), true);
            let mut rx = bus.subscribe();
            bus.reconcile_interrupted(
                &task,
                (!dropped).then_some(sample),
                4096,
                ChunkAlign::Standard4KiB,
            );

            let row = &bus.task_snapshots()[0];
            assert_eq!(
                (row.bytes_done, row.chunks_done, row.total_chunks),
                (8192, total_chunks - 1, total_chunks)
            );
            assert!(matches!(rx.try_recv(), Ok(EngineEvent::TransferProgress(p)) if &p == row));
        }
    }
}

#[test]
fn interrupted_download_counts_interior_gaps_with_the_attempt_alignment() {
    for (align, planned) in [(ChunkAlign::Standard4KiB, 3), (ChunkAlign::Precise1KiB, 2)] {
        let bus = EngineEventBus::new(16, Duration::ZERO);
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 32_768, 1);
        task.state = TransferState::Running;
        // Resuming with bytes 12..16 KiB on disk leaves an interior gap
        // of 12 KiB. Standard mode splits it into 8 + 4 KiB requests.
        task.bitmap.mark_range_done(12_288, 4096);
        let mut sample = sample_progress(task.id, 4096);
        sample.total_bytes = 32_768;
        sample.total_chunks = planned;
        sample.chunks_done = 0;
        bus.emit_progress(sample, true);

        task.bitmap.mark_range_done(16_384, 16_384);
        bus.reconcile_interrupted(&task, None, 16_384, align);
        let row = &bus.task_snapshots()[0];
        assert_eq!(
            (row.bytes_done, row.chunks_done, row.total_chunks),
            (20_480, 1, planned)
        );
    }
}
