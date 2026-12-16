use super::*;
use tdl_testkit::{InMemBackend, InMemHooks};

fn manager(backend: Arc<InMemBackend>) -> TakeoutManager {
    TakeoutManager::new(
        backend,
        TakeoutConfig::default(),
        EngineEventBus::new(32, Duration::ZERO),
    )
}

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
    let manager = manager(Arc::new(InMemBackend::with_hooks(1, outcomes.clone())));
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

#[derive(Default)]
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
    check_interrupted_init(false).await;
}

async fn check_interrupted_init(drop_future: bool) {
    let hooks = Arc::new(CanceledInitHooks::default());
    let manager = manager(Arc::new(InMemBackend::with_hooks(0, hooks.clone())));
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

    if drop_future {
        assert!(
            tokio::time::timeout(Duration::from_millis(20), acquire.as_mut())
                .await
                .is_err()
        );
        drop(acquire);
    } else {
        cancel.cancel();
        let err = tokio::time::timeout(Duration::from_secs(1), acquire.as_mut())
            .await
            .expect("canceled acquire must return promptly")
            .expect_err("acquire canceled");
        assert!(err.is_canceled());
    }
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
    check_interrupted_init(true).await;
}

#[tokio::test]
async fn queued_takeout_acquire_returns_when_canceled() {
    let manager = manager(Arc::new(InMemBackend::new(0)));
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
async fn cancel_during_drain_preserves_current_and_queued_cleanup() {
    let pending = CleanupTasks::default();
    let release = CancelToken::new();
    let handles = (0..2)
        .map(|_| {
            let release = release.clone();
            tokio::spawn(async move { release.cancelled().await })
        })
        .collect();
    let cancel = CancelToken::new();
    cancel.cancel();
    let error = PendingCleanupGuard::new(&pending, handles)
        .drain(Some(&cancel))
        .await
        .expect_err("drain should observe cancellation");
    assert!(error.is_canceled());
    let restored = std::mem::take(&mut *pending.lock().expect("cleanup queue"));
    assert_eq!(restored.len(), 2);
    release.cancel();
    for handle in restored {
        handle.await.expect("cleanup completed");
    }
}

fn block_cleanup(manager: &TakeoutManager) -> (Arc<tokio::sync::Notify>, Arc<AtomicBool>) {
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
    (release, completed)
}

fn drop_during_cleanup(manager: &TakeoutManager, operation: impl Future) {
    let pending = || manager.cleanup_task.lock().expect("cleanup queue").len();
    {
        let mut op = std::pin::pin!(operation);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(op.as_mut().poll(&mut cx).is_pending());
        assert_eq!(pending(), 0, "operation must own the handle while draining");
    }
    assert_eq!(
        pending(),
        1,
        "dropping the operation must restore the handle"
    );
}

#[tokio::test]
async fn dropping_acquire_or_finish_mid_drain_restores_pending_cleanup_handles() {
    let manager = manager(Arc::new(InMemBackend::new(0)));
    let (release, completed) = block_cleanup(&manager);
    let cancel = CancelToken::new();
    drop_during_cleanup(&manager, manager.acquire(&cancel));
    drop_during_cleanup(&manager, manager.finish(true));

    release.notify_one();
    manager.finish(true).await.expect("finish drains cleanup");
    assert!(completed.load(Ordering::Acquire));
}

#[tokio::test]
async fn dropping_finish_mid_drain_preserves_active_takeout_session_for_later_finish() {
    let backend = Arc::new(InMemBackend::new(0));
    let manager = manager(Arc::clone(&backend));
    let cancel = CancelToken::new();
    let lease = manager.acquire(&cancel).await.expect("acquire");
    let id = lease.id();

    let (release, completed) = block_cleanup(&manager);
    drop_during_cleanup(&manager, manager.finish(true));
    assert_eq!(manager.slot.lock().await.id, Some(id));

    release.notify_one();
    manager.finish(true).await.expect("subsequent finish");
    assert!(completed.load(Ordering::Acquire));
    assert!(manager.slot.lock().await.id.is_none());
    drop(lease);
}
