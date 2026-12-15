use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tdl_protocol::{ProtocolError, TakeoutBackend, TakeoutConfig, TakeoutSessionId};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::CancelToken;
use crate::error::EngineError;
use crate::events::{EngineEvent, EngineEventBus, RateLimitKind};

#[derive(Debug, Default)]
struct TakeoutSlot {
    id: Option<TakeoutSessionId>,
    usage: Arc<TakeoutUsage>,
}

#[derive(Debug, Default)]
struct TakeoutUsage {
    active_users: AtomicUsize,
    finished: AtomicBool,
    failed: AtomicBool,
}

/// Cancel-safe drain guard for pending `finish_takeout` tasks: restores any uncompleted handles
/// back into `cleanup_task` on drop (whether via `CancelToken` or external future drop).
struct PendingCleanupGuard {
    cleanup_task: Arc<StdMutex<Vec<JoinHandle<()>>>>,
    current: Option<JoinHandle<()>>,
    remaining: VecDeque<JoinHandle<()>>,
}

impl PendingCleanupGuard {
    fn new(cleanup_task: Arc<StdMutex<Vec<JoinHandle<()>>>>, handles: Vec<JoinHandle<()>>) -> Self {
        Self {
            cleanup_task,
            current: None,
            remaining: handles.into(),
        }
    }

    async fn drain(&mut self, cancel: Option<&CancelToken>) -> Result<(), EngineError> {
        while let Some(handle) = self.remaining.pop_front() {
            let current = self.current.insert(handle);
            if let Some(cancel) = cancel {
                tokio::select! {
                    _ = current => {
                        self.current = None;
                    }
                    () = cancel.cancelled() => {
                        return Err(EngineError::Canceled);
                    }
                }
            } else {
                let _ = current.await;
                self.current = None;
            }
        }
        Ok(())
    }
}

impl Drop for PendingCleanupGuard {
    fn drop(&mut self) {
        if self.current.is_none() && self.remaining.is_empty() {
            return;
        }
        let mut tasks = self
            .cleanup_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(handle) = self.current.take() {
            tasks.push(handle);
        }
        tasks.extend(self.remaining.drain(..));
    }
}

async fn finish_takeout_after_cancel(backend: Arc<dyn TakeoutBackend>, id: TakeoutSessionId) {
    if let Err(err) = backend.finish_takeout(id, false).await {
        tracing::warn!(takeout_id = id.0, error = %err, "failed to finish canceled takeout init");
    }
}

async fn finish_canceled_takeout_init(
    backend: Arc<dyn TakeoutBackend>,
    init: JoinHandle<Result<TakeoutSessionId, ProtocolError>>,
) {
    match init.await {
        Ok(Ok(id)) => finish_takeout_after_cancel(backend, id).await,
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "takeout init failed after cancellation");
        }
        Err(err) => {
            tracing::warn!(error = %err, "takeout init task failed after cancellation");
        }
    }
}

struct InflightTakeoutInit {
    task: Option<JoinHandle<Result<TakeoutSessionId, ProtocolError>>>,
    backend: Arc<dyn TakeoutBackend>,
    cleanup_task: Arc<StdMutex<Vec<JoinHandle<()>>>>,
    rt: tokio::runtime::Handle,
}

impl InflightTakeoutInit {
    fn new(
        backend: Arc<dyn TakeoutBackend>,
        config: TakeoutConfig,
        cleanup_task: Arc<StdMutex<Vec<JoinHandle<()>>>>,
        rt: tokio::runtime::Handle,
    ) -> Self {
        let task_backend = Arc::clone(&backend);
        Self {
            task: Some(tokio::spawn(async move {
                task_backend.init_takeout(&config).await
            })),
            backend,
            cleanup_task,
            rt,
        }
    }
}

impl Drop for InflightTakeoutInit {
    fn drop(&mut self) {
        let Some(task) = self.task.take() else {
            return;
        };
        let backend = Arc::clone(&self.backend);
        let handle = self.rt.spawn(async move {
            finish_canceled_takeout_init(backend, task).await;
        });
        self.cleanup_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(handle);
    }
}

/// RAII lease on an active Telegram takeout session.
///
/// If dropped without calling [`TakeoutLease::finish`], `Drop` spawns an async cleanup
/// calling `finish_takeout(id, false)` once the last active lease is released.
pub struct TakeoutLease {
    id: TakeoutSessionId,
    backend: Arc<dyn TakeoutBackend>,
    usage: Arc<TakeoutUsage>,
    cleanup_task: Arc<StdMutex<Vec<JoinHandle<()>>>>,
    rt: tokio::runtime::Handle,
    explicitly_finished: bool,
}

impl std::fmt::Debug for TakeoutLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TakeoutLease")
            .field("id", &self.id)
            .field(
                "active_users",
                &self.usage.active_users.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl TakeoutLease {
    pub(crate) fn uses_backend(&self, backend: &Arc<dyn tdl_protocol::MtprotoBackend>) -> bool {
        std::ptr::addr_eq(Arc::as_ptr(&self.backend), Arc::as_ptr(backend))
    }

    /// Returns the active [`TakeoutSessionId`].
    pub fn id(&self) -> TakeoutSessionId {
        self.id
    }

    /// The last lease finishes the session. Every lease must finish
    /// successfully for the shared session to report success.
    pub async fn finish(mut self, success: bool) -> Result<(), EngineError> {
        self.explicitly_finished = true;
        if let Some(rx) = self.release(Some(success)) {
            rx.await.map_err(|_| EngineError::Canceled)??;
        }
        Ok(())
    }

    // Only explicit finish needs a receiver; drop still registers cleanup for the manager.
    // Holding `cleanup_task` across the decrement and spawn prevents `acquire` / `finish`
    // from observing `active_users == 0` before the cleanup handle is registered.
    fn release(
        &self,
        success: Option<bool>,
    ) -> Option<tokio::sync::oneshot::Receiver<Result<(), ProtocolError>>> {
        let mut guard = self.cleanup_task.lock().unwrap_or_else(|p| p.into_inner());
        if success != Some(true) {
            self.usage.failed.store(true, Ordering::Release);
        }
        if self.usage.active_users.fetch_sub(1, Ordering::AcqRel) != 1 {
            return None;
        }
        if self.usage.finished.swap(true, Ordering::AcqRel) {
            return None;
        }
        let (tx, rx) = if success.is_some() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let id = self.id;
        let backend = Arc::clone(&self.backend);
        let all_succeeded = !self.usage.failed.load(Ordering::Acquire);
        let task = self.rt.spawn(async move {
            let res = backend.finish_takeout(id, all_succeeded).await;
            if let Some(tx) = tx {
                let _ = tx.send(res);
            } else if let Err(err) = res {
                tracing::warn!(takeout_id = id.0, error = %err, "fallback finish_takeout failed");
            }
        });
        guard.retain(|h| !h.is_finished());
        guard.push(task);
        rx
    }
}

impl Drop for TakeoutLease {
    fn drop(&mut self) {
        if !self.explicitly_finished {
            self.release(None);
        }
    }
}

/// Coordinator for `account.initTakeoutSession` / `account.finishTakeoutSession`.
///
/// Session setup is single-flight: [`Self::acquire`] holds the slot lock across
/// `init_takeout`, so concurrent callers wait for one session instead of each starting their
/// own. Leases share that session through an atomic user count. No `MediaPool` or
/// `DcPoolCoordinator` lock is held across network awaits.
pub struct TakeoutManager {
    backend: Arc<dyn TakeoutBackend>,
    config: TakeoutConfig,
    bus: EngineEventBus,
    slot: Mutex<TakeoutSlot>,
    cleanup_task: Arc<StdMutex<Vec<JoinHandle<()>>>>,
}

impl std::fmt::Debug for TakeoutManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TakeoutManager")
            .field("config", &self.config)
            .finish()
    }
}

fn try_increment_nonzero(counter: &AtomicUsize) -> bool {
    let mut current = counter.load(Ordering::Acquire);
    while current > 0 {
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
    false
}

impl TakeoutManager {
    /// Creates a new takeout manager for `backend` and `config`.
    pub fn new(
        backend: Arc<dyn TakeoutBackend>,
        config: TakeoutConfig,
        bus: EngineEventBus,
    ) -> Self {
        Self {
            backend,
            config,
            bus,
            slot: Mutex::new(TakeoutSlot::default()),
            cleanup_task: Arc::new(StdMutex::new(Vec::new())),
        }
    }

    /// Acquires a shared [`TakeoutLease`], initializing a session if none is active
    /// and cooperatively retrying `TAKEOUT_INIT_DELAY_X`.
    pub async fn acquire(&self, cancel: &CancelToken) -> Result<TakeoutLease, EngineError> {
        let rt = tokio::runtime::Handle::current();
        loop {
            let delay_secs = {
                let mut guard = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(EngineError::Canceled),
                    guard = self.slot.lock() => guard,
                };
                // Check reuse and drain any in-flight `finish_takeout` under `cleanup_task`
                // so a concurrent `release` cannot decrement `active_users` to 0 after our
                // drain and spawn `finish_takeout` concurrently with `init_takeout`.
                let pending_cleanups = {
                    let mut tasks = self
                        .cleanup_task
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(id) = guard.id
                        && !guard.usage.finished.load(Ordering::Acquire)
                        && try_increment_nonzero(&guard.usage.active_users)
                    {
                        return Ok(TakeoutLease {
                            id,
                            backend: Arc::clone(&self.backend),
                            usage: Arc::clone(&guard.usage),
                            cleanup_task: Arc::clone(&self.cleanup_task),
                            rt: rt.clone(),
                            explicitly_finished: false,
                        });
                    }
                    std::mem::take(&mut *tasks)
                };
                let mut cleanup_guard =
                    PendingCleanupGuard::new(Arc::clone(&self.cleanup_task), pending_cleanups);
                cleanup_guard.drain(Some(cancel)).await?;

                let mut init = InflightTakeoutInit::new(
                    Arc::clone(&self.backend),
                    self.config.clone(),
                    Arc::clone(&self.cleanup_task),
                    rt.clone(),
                );
                let init_res = tokio::select! {
                    r = init.task.as_mut().expect("takeout init task missing") => r,
                    () = cancel.cancelled() => return Err(EngineError::Canceled),
                };
                init.task = None;
                let init_res = init_res.map_err(|err| {
                    EngineError::Protocol(format!("takeout initialization task failed: {err}"))
                })?;
                match init_res {
                    Ok(id) => {
                        if cancel.is_cancelled() {
                            let backend = Arc::clone(&self.backend);
                            let handle = tokio::spawn(finish_takeout_after_cancel(backend, id));
                            self.cleanup_task
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .push(handle);
                            return Err(EngineError::Canceled);
                        }
                        let usage = Arc::new(TakeoutUsage {
                            active_users: AtomicUsize::new(1),
                            ..Default::default()
                        });
                        guard.id = Some(id);
                        guard.usage = Arc::clone(&usage);
                        return Ok(TakeoutLease {
                            id,
                            backend: Arc::clone(&self.backend),
                            usage,
                            cleanup_task: Arc::clone(&self.cleanup_task),
                            rt: rt.clone(),
                            explicitly_finished: false,
                        });
                    }
                    Err(ProtocolError::TakeoutInitDelay { seconds }) => seconds,
                    Err(err) => return Err(EngineError::from(err)),
                }
            };

            let wait_secs = crate::rate_limit::clamp_cooldown_secs(delay_secs);
            let until_ms = crate::rate_limit::cooldown_until_unix_ms(wait_secs);
            self.bus.emit(EngineEvent::RateLimitWait {
                task_id: None,
                dc_id: Some(self.backend.home_dc()),
                peer_id: None,
                wait_seconds: wait_secs,
                premium: false,
                kind: RateLimitKind::TakeoutInitDelay,
                until_ms,
            });
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(u64::from(wait_secs))) => {}
                () = cancel.cancelled() => return Err(EngineError::Canceled),
            }
        }
    }

    /// Explicitly finishes any active takeout session and awaits any pending drop cleanup.
    pub async fn finish(&self, success: bool) -> Result<(), EngineError> {
        let mut guard = self.slot.lock().await;
        // Drain any already-queued drop cleanup before claiming `guard.id` so cancellation
        // mid-drain leaves the active session untouched for a later `finish` or lease drop.
        let initial_handles = {
            let mut tasks = self
                .cleanup_task
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *tasks)
        };
        let mut initial_guard =
            PendingCleanupGuard::new(Arc::clone(&self.cleanup_task), initial_handles);
        initial_guard.drain(None).await?;

        let (pending_handles, rx) = {
            let mut tasks = self
                .cleanup_task
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut handles = std::mem::take(&mut *tasks);
            let rx = match guard.id.take() {
                Some(id) if !guard.usage.finished.swap(true, Ordering::AcqRel) => {
                    let success = success && !guard.usage.failed.load(Ordering::Acquire);
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let backend = Arc::clone(&self.backend);
                    let handle = tokio::runtime::Handle::current().spawn(async move {
                        let res = backend.finish_takeout(id, success).await;
                        if let Err(Err(err)) = tx.send(res) {
                            tracing::warn!(
                                takeout_id = id.0,
                                error = %err,
                                "detached finish_takeout failed"
                            );
                        }
                    });
                    handles.push(handle);
                    Some(rx)
                }
                _ => None,
            };
            (handles, rx)
        };
        let mut cleanup_guard =
            PendingCleanupGuard::new(Arc::clone(&self.cleanup_task), pending_handles);
        cleanup_guard.drain(None).await?;
        if let Some(rx) = rx {
            rx.await.map_err(|_| EngineError::Canceled)??;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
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
}
