use super::*;
use tdl_testkit::InMemHooks;

#[tokio::test]
async fn shared_takeout_reports_failure_if_any_lease_failed_or_was_dropped() {
    #[derive(Default)]
    struct Outcomes(StdMutex<Vec<bool>>);

    #[async_trait::async_trait]
    impl InMemHooks for Outcomes {
        async fn on_finish_takeout(
            &self,
            _id: TakeoutSessionId,
            success: bool,
        ) -> Option<Result<(), ProtocolError>> {
            self.0.lock().expect("outcomes").push(success);
            Some(Ok(()))
        }
    }

    let outcomes = Arc::new(Outcomes::default());
    let manager = TakeoutManager::new(
        Arc::new(tdl_testkit::InMemBackend::with_hooks(1, outcomes.clone())),
        TakeoutConfig::default(),
        EngineEventBus::new(32, Duration::ZERO),
    );
    let cancel = CancelToken::new();
    for (first, last) in [
        (Some(false), Some(true)),
        (Some(true), Some(false)),
        (None, Some(true)),
        (Some(true), None),
        (Some(true), Some(true)),
    ] {
        let a = manager.acquire(&cancel).await.expect("first");
        let b = manager.acquire(&cancel).await.expect("second");
        for (lease, outcome) in [(a, first), (b, last)] {
            match outcome {
                Some(ok) => lease.finish(ok).await.expect("finish lease"),
                None => drop(lease),
            }
        }
        manager.finish(true).await.expect("drain cleanup");
    }
    let a = manager.acquire(&cancel).await.expect("first");
    let b = manager.acquire(&cancel).await.expect("second");
    a.finish(false).await.expect("failed lease");
    manager.finish(true).await.expect("finish from manager");
    drop(b);
    manager.finish(true).await.expect("drain cleanup");
    assert_eq!(
        *outcomes.0.lock().expect("outcomes"),
        [false, false, false, false, true, false]
    );
}

struct CanceledInitHooks {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
    finished: tokio::sync::Notify,
    init_calls: AtomicUsize,
    finish_calls: AtomicUsize,
}

#[async_trait::async_trait]
impl InMemHooks for CanceledInitHooks {
    async fn on_init_takeout(
        &self,
        _config: &TakeoutConfig,
    ) -> Option<Result<TakeoutSessionId, ProtocolError>> {
        self.init_calls.fetch_add(1, Ordering::Relaxed);
        self.started.notify_one();
        self.release.notified().await;
        Some(Ok(TakeoutSessionId(77)))
    }

    async fn on_finish_takeout(
        &self,
        id: TakeoutSessionId,
        success: bool,
    ) -> Option<Result<(), ProtocolError>> {
        assert_eq!(id, TakeoutSessionId(77));
        assert!(!success);
        self.finish_calls.fetch_add(1, Ordering::Relaxed);
        self.finished.notify_one();
        Some(Ok(()))
    }
}

#[tokio::test]
async fn canceling_inflight_takeout_init_finishes_the_created_session() {
    let hooks = Arc::new(CanceledInitHooks {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        finished: tokio::sync::Notify::new(),
        init_calls: AtomicUsize::new(0),
        finish_calls: AtomicUsize::new(0),
    });
    let manager = TakeoutManager::new(
        Arc::new(tdl_testkit::InMemBackend::with_hooks(0, hooks.clone()))
            as Arc<dyn TakeoutBackend>,
        TakeoutConfig::default(),
        EngineEventBus::new(32, Duration::ZERO),
    );
    let cancel = CancelToken::new();
    let mut acquire = Box::pin(manager.acquire(&cancel));
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::select! {
            _ = hooks.started.notified() => {}
            res = acquire.as_mut() => panic!("acquire finished before init started: {res:?}"),
        }
    })
    .await
    .expect("init must start");

    cancel.cancel();
    let err = tokio::time::timeout(Duration::from_secs(1), acquire.as_mut())
        .await
        .expect("canceled acquire must return promptly")
        .expect_err("acquire canceled");
    assert!(err.is_canceled());
    assert_eq!(hooks.init_calls.load(Ordering::Relaxed), 1);
    assert_eq!(hooks.finish_calls.load(Ordering::Relaxed), 0);

    hooks.release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), hooks.finished.notified())
        .await
        .expect("late init result must be finished");
    assert_eq!(hooks.finish_calls.load(Ordering::Relaxed), 1);
    manager
        .finish(true)
        .await
        .expect("drain canceled init cleanup");
    assert!(manager.slot.lock().await.id.is_none());
}

#[tokio::test]
async fn dropping_inflight_takeout_init_finishes_the_created_session() {
    let hooks = Arc::new(CanceledInitHooks {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        finished: tokio::sync::Notify::new(),
        init_calls: AtomicUsize::new(0),
        finish_calls: AtomicUsize::new(0),
    });
    let manager = TakeoutManager::new(
        Arc::new(tdl_testkit::InMemBackend::with_hooks(0, hooks.clone()))
            as Arc<dyn TakeoutBackend>,
        TakeoutConfig::default(),
        EngineEventBus::new(32, Duration::ZERO),
    );
    let cancel = CancelToken::new();
    let mut acquire = Box::pin(manager.acquire(&cancel));
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::select! {
            _ = hooks.started.notified() => {}
            res = acquire.as_mut() => panic!("acquire finished before init started: {res:?}"),
        }
    })
    .await
    .expect("init must start");

    assert!(
        tokio::time::timeout(Duration::from_millis(20), acquire.as_mut())
            .await
            .is_err()
    );
    drop(acquire);
    hooks.release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), hooks.finished.notified())
        .await
        .expect("dropped acquire must finish late init result");
    assert_eq!(hooks.finish_calls.load(Ordering::Relaxed), 1);
    manager
        .finish(true)
        .await
        .expect("drain dropped init cleanup");
}

#[tokio::test]
async fn queued_takeout_acquire_returns_when_canceled() {
    let manager = TakeoutManager::new(
        Arc::new(tdl_testkit::InMemBackend::new(0)),
        TakeoutConfig::default(),
        EngineEventBus::new(32, Duration::ZERO),
    );
    let _initializing = manager.slot.lock().await;
    let cancel = CancelToken::new();
    let mut queued = std::pin::pin!(manager.acquire(&cancel));
    assert!(
        tokio::time::timeout(Duration::ZERO, queued.as_mut())
            .await
            .is_err()
    );
    cancel.cancel();
    let err = tokio::time::timeout(Duration::from_secs(1), queued)
        .await
        .expect("queued caller must not wait for initialization")
        .expect_err("acquire canceled");
    assert!(err.is_canceled());
}

#[tokio::test]
async fn dropping_acquire_or_finish_mid_drain_restores_pending_cleanup_handles() {
    let manager = TakeoutManager::new(
        Arc::new(tdl_testkit::InMemBackend::new(0)),
        TakeoutConfig::default(),
        EngineEventBus::new(32, Duration::ZERO),
    );
    let release = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(AtomicBool::new(false));
    let release_bg = Arc::clone(&release);
    let completed_bg = Arc::clone(&completed);
    let bg = tokio::spawn(async move {
        release_bg.notified().await;
        completed_bg.store(true, Ordering::Release);
    });
    manager
        .cleanup_task
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(bg);

    // Externally drop `acquire` mid-drain (without firing its CancelToken).
    let cancel = CancelToken::new();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), manager.acquire(&cancel))
            .await
            .is_err()
    );
    assert_eq!(
        manager
            .cleanup_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len(),
        1,
        "dropping acquire mid-drain must restore uncompleted cleanup handle"
    );

    // Externally drop `finish` mid-drain as well.
    assert!(
        tokio::time::timeout(Duration::from_millis(20), manager.finish(true))
            .await
            .is_err()
    );
    assert_eq!(
        manager
            .cleanup_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len(),
        1,
        "dropping finish mid-drain must restore uncompleted cleanup handle"
    );

    // Once the background cleanup completes, a subsequent `finish` must await it cleanly.
    release.notify_one();
    manager.finish(true).await.expect("finish drains cleanup");
    assert!(completed.load(Ordering::Acquire));
}

#[tokio::test]
async fn dropping_finish_mid_drain_preserves_active_takeout_session_for_later_finish() {
    let backend = Arc::new(tdl_testkit::InMemBackend::new(0));
    let manager = TakeoutManager::new(
        Arc::clone(&backend) as Arc<dyn TakeoutBackend>,
        TakeoutConfig::default(),
        EngineEventBus::new(32, Duration::ZERO),
    );
    let cancel = CancelToken::new();
    let lease = manager.acquire(&cancel).await.expect("acquire");
    let id = lease.id();

    let release = Arc::new(tokio::sync::Notify::new());
    let release_bg = Arc::clone(&release);
    let bg = tokio::spawn(async move {
        release_bg.notified().await;
    });
    manager
        .cleanup_task
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(bg);

    // Cancel `finish` while blocked draining the prior cleanup task.
    assert!(
        tokio::time::timeout(Duration::from_millis(20), manager.finish(true))
            .await
            .is_err()
    );
    // Active session must still be intact because `finish` was cancelled before claiming it.
    assert_eq!(manager.slot.lock().await.id, Some(id));

    release.notify_one();
    manager.finish(true).await.expect("subsequent finish");
    assert!(manager.slot.lock().await.id.is_none());
    drop(lease);
}
