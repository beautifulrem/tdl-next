use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tdl_protocol::{ProtocolError, TakeoutBackend, TakeoutConfig, TakeoutSessionId};
use tokio::sync::{Mutex, oneshot};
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

type CleanupTasks = StdMutex<Vec<JoinHandle<()>>>;

/// Cancel-safe drain guard for pending `finish_takeout` tasks: restores any uncompleted handles
/// back into `cleanup_task` on drop (whether via `CancelToken` or external future drop).
struct PendingCleanupGuard<'a> {
    cleanup_task: &'a CleanupTasks,
    remaining: VecDeque<JoinHandle<()>>,
}

impl<'a> PendingCleanupGuard<'a> {
    fn new(cleanup_task: &'a CleanupTasks, handles: Vec<JoinHandle<()>>) -> Self {
        Self {
            cleanup_task,
            remaining: handles.into(),
        }
    }

    async fn drain(mut self, cancel: Option<&CancelToken>) -> Result<(), EngineError> {
        // Keep the current handle in the queue across both cancellation paths.
        while let Some(current) = self.remaining.front_mut() {
            let result = if let Some(cancel) = cancel {
                tokio::select! {
                    result = current => result,
                    () = cancel.cancelled() => return Err(EngineError::Canceled),
                }
            } else {
                current.await
            };
            self.remaining.pop_front();
            if let Err(err) = result {
                tracing::warn!(error = %err, "takeout cleanup task failed");
            }
        }
        Ok(())
    }
}

impl Drop for PendingCleanupGuard<'_> {
    fn drop(&mut self) {
        if !self.remaining.is_empty() {
            self.cleanup_task
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .extend(self.remaining.drain(..));
        }
    }
}

async fn finish_takeout(
    backend: Arc<dyn TakeoutBackend>,
    id: TakeoutSessionId,
    success: bool,
    tx: Option<oneshot::Sender<Result<(), ProtocolError>>>,
) {
    let result = backend.finish_takeout(id, success).await;
    let undelivered = match tx {
        Some(tx) => tx.send(result).err(),
        None => Some(result),
    };
    if let Some(Err(err)) = undelivered {
        tracing::warn!(takeout_id = id.0, error = %err, "detached finish_takeout failed");
    }
}

async fn finish_canceled_takeout_init(
    backend: Arc<dyn TakeoutBackend>,
    init: JoinHandle<Result<TakeoutSessionId, ProtocolError>>,
) {
    match init.await {
        Ok(Ok(id)) => finish_takeout(backend, id, false, None).await,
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
    cleanup_task: Arc<CleanupTasks>,
    rt: tokio::runtime::Handle,
}

impl InflightTakeoutInit {
    fn new(
        backend: Arc<dyn TakeoutBackend>,
        config: TakeoutConfig,
        cleanup_task: Arc<CleanupTasks>,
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
    cleanup_task: Arc<CleanupTasks>,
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

    pub(crate) async fn finish_with_notice(
        self,
        success: bool,
        bus: &EngineEventBus,
    ) -> Option<&'static str> {
        let err = self.finish(success).await.err()?;
        let warning = "Could not close the Telegram Takeout session";
        tracing::warn!(error = %err, "{warning}");
        bus.warn(warning.to_owned());
        Some(warning)
    }

    // Only explicit finish needs a receiver; drop still registers cleanup for the manager.
    // Holding `cleanup_task` across the decrement and spawn prevents `acquire` / `finish`
    // from observing `active_users == 0` before the cleanup handle is registered.
    fn release(
        &self,
        success: Option<bool>,
    ) -> Option<oneshot::Receiver<Result<(), ProtocolError>>> {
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
        let (tx, rx) = success.map(|_| oneshot::channel()).unzip();
        let task = self.rt.spawn(finish_takeout(
            Arc::clone(&self.backend),
            self.id,
            !self.usage.failed.load(Ordering::Acquire),
            tx,
        ));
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
    cleanup_task: Arc<CleanupTasks>,
}

impl std::fmt::Debug for TakeoutManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TakeoutManager")
            .field("config", &self.config)
            .finish()
    }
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
        let lease = |id, usage| TakeoutLease {
            id,
            backend: Arc::clone(&self.backend),
            usage,
            cleanup_task: Arc::clone(&self.cleanup_task),
            rt: rt.clone(),
            explicitly_finished: false,
        };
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
                    {
                        // release() marks the last user finished under the same lock.
                        guard.usage.active_users.fetch_add(1, Ordering::AcqRel);
                        return Ok(lease(id, Arc::clone(&guard.usage)));
                    }
                    std::mem::take(&mut *tasks)
                };
                PendingCleanupGuard::new(&self.cleanup_task, pending_cleanups)
                    .drain(Some(cancel))
                    .await?;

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
                            let handle = tokio::spawn(finish_takeout(backend, id, false, None));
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
                        return Ok(lease(id, usage));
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
        PendingCleanupGuard::new(&self.cleanup_task, initial_handles)
            .drain(None)
            .await?;

        let (pending_handles, rx) = {
            let mut tasks = self
                .cleanup_task
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut handles = std::mem::take(&mut *tasks);
            let rx = match guard.id.take() {
                Some(id) if !guard.usage.finished.swap(true, Ordering::AcqRel) => {
                    let success = success && !guard.usage.failed.load(Ordering::Acquire);
                    let (tx, rx) = oneshot::channel();
                    handles.push(tokio::spawn(finish_takeout(
                        Arc::clone(&self.backend),
                        id,
                        success,
                        Some(tx),
                    )));
                    Some(rx)
                }
                _ => None,
            };
            (handles, rx)
        };
        PendingCleanupGuard::new(&self.cleanup_task, pending_handles)
            .drain(None)
            .await?;
        if let Some(rx) = rx {
            rx.await.map_err(|_| EngineError::Canceled)??;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
