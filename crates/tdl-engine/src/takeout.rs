use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tdl_protocol::{MtprotoBackend, ProtocolError, TakeoutConfig, TakeoutSessionId};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::CancelToken;
use crate::error::EngineError;
use crate::events::{EngineEvent, EngineEventBus, RateLimitKind};

#[derive(Debug)]
struct TakeoutSlot {
    id: Option<TakeoutSessionId>,
    active_users: Arc<AtomicUsize>,
    finished: Arc<AtomicBool>,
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

/// RAII lease on an active Telegram takeout session.
///
/// If dropped without calling [`TakeoutLease::finish`], `Drop` spawns an async cleanup
/// calling `finish_takeout(id, false)` once the last active lease is released.
pub struct TakeoutLease {
    id: TakeoutSessionId,
    backend: Arc<dyn MtprotoBackend>,
    active_users: Arc<AtomicUsize>,
    finished: Arc<AtomicBool>,
    cleanup_task: Arc<StdMutex<Vec<JoinHandle<()>>>>,
    rt: tokio::runtime::Handle,
    explicitly_finished: bool,
}

impl std::fmt::Debug for TakeoutLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TakeoutLease")
            .field("id", &self.id)
            .field("active_users", &self.active_users.load(Ordering::Relaxed))
            .finish()
    }
}

impl TakeoutLease {
    /// Returns the active [`TakeoutSessionId`].
    pub fn id(&self) -> TakeoutSessionId {
        self.id
    }

    /// Explicitly finishes the takeout session when this is the last active lease.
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
        if self.active_users.fetch_sub(1, Ordering::AcqRel) != 1 {
            return None;
        }
        if self.finished.swap(true, Ordering::AcqRel) {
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
        let task = self.rt.spawn(async move {
            let res = backend.finish_takeout(id, success.unwrap_or(false)).await;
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
    backend: Arc<dyn MtprotoBackend>,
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
        backend: Arc<dyn MtprotoBackend>,
        config: TakeoutConfig,
        bus: EngineEventBus,
    ) -> Self {
        Self {
            backend,
            config,
            bus,
            slot: Mutex::new(TakeoutSlot {
                id: None,
                active_users: Arc::new(AtomicUsize::new(0)),
                finished: Arc::new(AtomicBool::new(false)),
            }),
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
                        && !guard.finished.load(Ordering::Acquire)
                        && try_increment_nonzero(&guard.active_users)
                    {
                        return Ok(TakeoutLease {
                            id,
                            backend: Arc::clone(&self.backend),
                            active_users: Arc::clone(&guard.active_users),
                            finished: Arc::clone(&guard.finished),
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

                let init_res = tokio::select! {
                    r = self.backend.init_takeout(&self.config) => r,
                    () = cancel.cancelled() => return Err(EngineError::Canceled),
                };
                match init_res {
                    Ok(id) => {
                        let active_users = Arc::new(AtomicUsize::new(1));
                        let finished = Arc::new(AtomicBool::new(false));
                        guard.id = Some(id);
                        guard.active_users = Arc::clone(&active_users);
                        guard.finished = Arc::clone(&finished);
                        return Ok(TakeoutLease {
                            id,
                            backend: Arc::clone(&self.backend),
                            active_users,
                            finished,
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
                Some(id) if !guard.finished.swap(true, Ordering::AcqRel) => {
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
            Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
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
