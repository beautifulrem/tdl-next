use super::*;

type StateChange = (Option<TransferState>, TransferState, Option<String>);

/// Drains the state changes announced for `id` since the last call.
fn drain_state_changes(
    rx: &mut broadcast::Receiver<EngineEvent>,
    id: TransferId,
) -> Vec<StateChange> {
    let mut changes = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(EngineEvent::TaskStateChanged {
                task_id,
                from,
                to,
                reason,
                ..
            }) if task_id == id => changes.push((from, to, reason)),
            Ok(_) => {}
            Err(broadcast::error::TryRecvError::Empty) => return changes,
            Err(err) => panic!("event stream broke: {err}"),
        }
    }
}

/// Poll the transfer only until it is live. The caller can now exercise a concurrent action.
pub(super) async fn wait_for_running(
    engine: &EngineHandle,
    id: TransferId,
    transfer: impl Future<Output: std::fmt::Debug>,
) {
    let mut events = engine.subscribe();
    let running = async {
        loop {
            if matches!(events.recv().await.expect("engine event"),
                EngineEvent::TaskStateChanged { task_id, to: TransferState::Running, .. } if task_id == id)
            {
                break;
            }
        }
    };
    tokio::select! {
        result = transfer => panic!("transfer {id} finished before Running: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(10), running) => result.expect("entered Running"),
    }
}

pub(super) async fn first_progress(mut events: broadcast::Receiver<EngineEvent>, id: TransferId) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let EngineEvent::TransferProgress(p) = events.recv().await.expect("progress event")
                && p.task_id == id
                && p.bytes_done > 0
            {
                break;
            }
        }
    })
    .await
    .expect("first committed bytes");
}

#[tokio::test]
async fn task_state_events_follow_each_transition() {
    use TransferState::{Canceled, Completed, Failed, Paused, Queued, Running, WaitingRateLimit};

    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(2 * 1024 * 1024, 0x5E);
    let loc = cluster.seed_file(5300, payload.clone()).await;
    let (tmp, engine, backend) = setup_engine(&cluster, crate::common::single_worker()).await;
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir).expect("mkdir");
    let request = |id: TransferId, name: &str, location: FileLocation| {
        download_request_for_file(
            Some(id),
            out_dir.clone(),
            name,
            payload.len() as u64,
            location,
            true,
            true,
        )
    };
    let mut rx = engine.subscribe();
    let last_error = async |id| {
        let task = engine.get_task(id).await.expect("get_task").expect("task");
        task.last_error
    };
    let paused_by = |from| {
        (
            Some(from),
            Paused,
            Some("paused by cancellation".to_string()),
        )
    };
    let canceled_from = |from| (Some(from), Canceled, Some("canceled".to_string()));

    // Paused by cancellation, paused again (no change), resumed, then completed past a flood wait.
    let a = TransferId::new();
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;
    let pause = async |id, name: &str| {
        let token = CancelToken::new();
        let progress = first_progress(engine.subscribe(), id);
        let (res, ()) = tokio::join!(
            engine.run_download(request(id, name, loc.clone()), token.clone()),
            async {
                progress.await;
                token.cancel();
            },
        );
        assert!(matches!(res, Err(EngineError::Canceled)), "got {res:?}");
    };
    pause(a, "a.bin").await;
    assert_eq!(
        last_error(a).await.as_deref(),
        Some("paused by cancellation")
    );
    engine.pause_task(a).await.expect("pause idle");
    engine.resume_task(a).await.expect("resume");
    assert_eq!(last_error(a).await, None);
    cluster
        .faults
        .update(|f| {
            f.chunk_delay = None;
            f.next_flood_wait = Some((1, false));
        })
        .await;
    engine
        .run_download(request(a, "a.bin", loc.clone()), engine.cancel_token())
        .await
        .expect("resumed download");
    assert_eq!(
        drain_state_changes(&mut rx, a),
        vec![
            (Some(Queued), Running, None),
            paused_by(Running),
            (Some(Paused), Queued, Some("resumed".to_string())),
            (Some(Queued), Running, None),
            (
                Some(Running),
                WaitingRateLimit,
                Some("flood wait 1s (premium=false)".to_string())
            ),
            (Some(WaitingRateLimit), Running, None),
            (Some(Running), Completed, None),
        ]
    );

    // Failed, then retried straight from Failed.
    let b = TransferId::new();
    let missing = FileLocation::Document {
        dc_id: 1,
        id: 5399,
        access_hash: 0,
        file_reference: vec![1, 2, 3],
        thumb_size: None,
    };
    let err = engine
        .run_download(request(b, "b.bin", missing), engine.cancel_token())
        .await
        .expect_err("missing file fails");
    assert_eq!(last_error(b).await, Some(err.to_string()));
    engine
        .run_download(request(b, "b.bin", loc.clone()), engine.cancel_token())
        .await
        .expect("retry after failure");
    assert_eq!(
        drain_state_changes(&mut rx, b),
        vec![
            (Some(Queued), Running, None),
            (Some(Running), Failed, Some(err.to_string())),
            (Some(Failed), Running, None),
            (Some(Running), Completed, None),
        ]
    );

    // Canceled while running, and canceled while paused.
    cluster
        .faults
        .update(|f| f.chunk_delay = Some(Duration::from_millis(60)))
        .await;
    let c = TransferId::new();
    let progress = first_progress(engine.subscribe(), c);
    let (res, ()) = tokio::join!(
        engine.run_download(request(c, "c.bin", loc.clone()), engine.cancel_token()),
        async {
            progress.await;
            engine.cancel_task(c).await.expect("cancel active");
        },
    );
    assert!(matches!(res, Err(EngineError::Canceled)), "got {res:?}");
    assert_eq!(
        drain_state_changes(&mut rx, c),
        vec![(Some(Queued), Running, None), canceled_from(Running)]
    );
    let d = TransferId::new();
    pause(d, "d.bin").await;
    engine.cancel_task(d).await.expect("cancel paused");
    assert_eq!(last_error(c).await.as_deref(), Some("canceled"));
    assert_eq!(last_error(d).await.as_deref(), Some("canceled"));
    assert_eq!(
        drain_state_changes(&mut rx, d),
        vec![
            (Some(Queued), Running, None),
            paused_by(Running),
            canceled_from(Paused),
        ]
    );

    // An upload reports the same lifecycle.
    cluster.faults.update(|f| f.chunk_delay = None).await;
    let src = tmp.path().join("e.bin");
    std::fs::write(&src, &payload).expect("write upload source");
    let e = TransferId::new();
    engine
        .run_upload(upload_request(Some(e), src, "e.bin"), engine.cancel_token())
        .await
        .expect("upload");
    assert_eq!(
        drain_state_changes(&mut rx, e),
        vec![
            (Some(Queued), Running, None),
            (Some(Running), Completed, None)
        ]
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
