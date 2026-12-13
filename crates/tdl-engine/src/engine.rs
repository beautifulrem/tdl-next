use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tdl_core::{AppProfile, TransferId, TransferState, TransferTask};
use tdl_protocol::{
    GrammersBackend, MediaPool, MtprotoBackend, TakeoutConfig, TakeoutSessionId, TdlSession,
};
use tdl_storage::{
    CachedPeerRecord, ReconcileReport, SecretStore, SessionRevision, StorageHandle,
    TaskStateUpdateOutcome,
};
use tokio::sync::{Mutex, RwLock, RwLockWriteGuard, broadcast, oneshot, watch};

use crate::CancelToken;
use crate::config::EngineConfig;
use crate::error::EngineError;
use crate::events::{DcPoolTelemetry, EngineEvent, EngineEventBus, EngineSnapshot};
use crate::pool::DcPoolCoordinator;
use crate::scheduler::{TransferKernel, now_unix_ms};
use crate::serve_stream::{ServeMediaEntry, ServeMediaRangeReader};
use crate::takeout::{TakeoutLease, TakeoutManager};
use crate::transfer_lock::{
    ExclusiveTransferLock, transfer_lock_path, try_exclusive_transfer_lock,
};
mod services;
#[cfg(test)]
mod tests;
mod transfers;

pub(crate) use crate::disk::{DestCollisionKey, dest_collision_key};
pub(crate) use transfers::ActiveDownloadPathsGuard;

const CTRL_NONE: u8 = 0;
const CTRL_PAUSE: u8 = 1;
const CTRL_CANCEL: u8 = 2;

// 0 = unclaimed
const CLAIM_ACTIVE: u8 = 1;
const CLAIM_SETTLED_PAUSED: u8 = 2;
const CLAIM_SETTLED_FAILED: u8 = 3;
const CLAIM_SETTLED_CANCELED: u8 = 4;
const CLAIM_SETTLED_COMPLETED: u8 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimPhase {
    Unclaimed,
    Active,
    Settled(TransferState),
}

/// Tracks whether a tracked transfer execution claimed its SQLite row and whether it already
/// committed a non-active terminal/idle state before returning to `run_tracked_task`.
#[derive(Debug, Default)]
pub(crate) struct ClaimTracker {
    phase: AtomicU8,
    pending: StdMutex<Option<oneshot::Receiver<()>>>,
}

impl ClaimTracker {
    pub(crate) fn begin_claim(&self) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(rx);
        tx
    }

    pub(crate) fn take_pending(&self) -> Option<oneshot::Receiver<()>> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub(crate) fn mark_active(&self) {
        self.phase.store(CLAIM_ACTIVE, Ordering::Release);
    }

    pub(crate) fn mark_settled(&self, state: TransferState) {
        let code = match state {
            TransferState::Paused => CLAIM_SETTLED_PAUSED,
            TransferState::Failed => CLAIM_SETTLED_FAILED,
            TransferState::Canceled => CLAIM_SETTLED_CANCELED,
            TransferState::Completed => CLAIM_SETTLED_COMPLETED,
            _ => return,
        };
        self.phase.store(code, Ordering::Release);
    }

    pub(crate) fn phase(&self) -> ClaimPhase {
        match self.phase.load(Ordering::Acquire) {
            CLAIM_ACTIVE => ClaimPhase::Active,
            CLAIM_SETTLED_PAUSED => ClaimPhase::Settled(TransferState::Paused),
            CLAIM_SETTLED_FAILED => ClaimPhase::Settled(TransferState::Failed),
            CLAIM_SETTLED_CANCELED => ClaimPhase::Settled(TransferState::Canceled),
            CLAIM_SETTLED_COMPLETED => ClaimPhase::Settled(TransferState::Completed),
            _ => ClaimPhase::Unclaimed,
        }
    }
}

#[derive(Debug)]
pub(crate) struct TaskControl {
    pub(crate) cancel: CancelToken,
    /// Highest explicit control action requested via `pause_task` / `cancel_task`:
    /// `CTRL_NONE` (0) < `CTRL_PAUSE` (1) < `CTRL_CANCEL` (2). Monotonically upgraded via `fetch_max`.
    requested_control: AtomicU8,
}

impl TaskControl {
    pub(crate) fn effective_pause_on_cancel(&self, pause_on_cancel: bool) -> bool {
        match self.requested_control.load(Ordering::Acquire) {
            CTRL_CANCEL => false,
            CTRL_PAUSE => true,
            _ => pause_on_cancel,
        }
    }
}

#[derive(Debug)]
enum ActiveTaskEntry {
    Running(Arc<TaskControl>),
    Transitioning(watch::Receiver<()>),
}

struct TaskTransitionGuard {
    inner: Arc<EngineInner>,
    task_id: TransferId,
    done: Option<watch::Sender<()>>,
    _locks: Option<crate::transfer_lock::TransferLocks>,
}

impl Drop for TaskTransitionGuard {
    fn drop(&mut self) {
        self.inner
            .active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.task_id);
        // Drop the sender AFTER removing from `active_tasks` so woken waiters observe the vacancy.
        drop(self.done.take());
    }
}

pub(crate) struct RetryKeyGuard {
    inner: Arc<EngineInner>,
    key: String,
}

impl std::fmt::Debug for RetryKeyGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetryKeyGuard")
            .field("key", &self.key)
            .finish()
    }
}

impl Drop for RetryKeyGuard {
    fn drop(&mut self) {
        self.inner
            .active_retry_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

pub(crate) struct EngineInner {
    pub(crate) config: EngineConfig,
    pub(crate) storage: StorageHandle,
    pub(crate) secrets: SecretStore,
    pub(crate) backend: Arc<dyn MtprotoBackend>,
    pub(crate) pool: Arc<DcPoolCoordinator>,
    pub(crate) kernel: TransferKernel,
    pub(crate) bus: EngineEventBus,
    pub(crate) root_cancel: CancelToken,
    session_binding: StdMutex<Option<(Option<i64>, SessionRevision)>>,
    login_commit: RwLock<()>,
    active_tasks: StdMutex<HashMap<TransferId, ActiveTaskEntry>>,
    active_download_paths: StdMutex<HashSet<DestCollisionKey>>,
    active_retry_keys: StdMutex<HashSet<String>>,
    rewrite_lock: StdMutex<()>,
    takeout_managers: Mutex<Vec<(TakeoutConfig, Arc<TakeoutManager>)>>,
    ntp_offset_ms: Option<i64>,
}

impl std::fmt::Debug for EngineInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineInner")
            .field("namespace", &self.config.app.namespace)
            .finish()
    }
}

/// Options for [`EngineHandle::open_for_namespace`].
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenNamespaceOptions {
    /// Return [`EngineError::AuthError`] when the namespace has no persisted session.
    pub require_auth: bool,
    /// Retry opening without the NTP probe if opening fails while `ntp_server` is set.
    pub fallback_without_ntp: bool,
}

/// Headless transfer engine handle (`Clone`, zero UI or HTTP-server dependencies).
#[derive(Debug, Clone)]
pub struct EngineHandle {
    inner: Arc<EngineInner>,
}

impl EngineHandle {
    /// Opens a headless [`EngineHandle`] backed by `storage`, `secrets`, `backend`, and `media_pool`.
    pub async fn open(
        config: EngineConfig,
        storage: StorageHandle,
        secrets: SecretStore,
        backend: Arc<dyn MtprotoBackend>,
        media_pool: Arc<dyn MediaPool>,
    ) -> Result<Self, EngineError> {
        config.app.validate()?;
        if config.event_channel_capacity > usize::MAX / 2 {
            return Err(EngineError::InvalidInput(format!(
                "event_channel_capacity must be at most {}, got {}",
                usize::MAX / 2,
                config.event_channel_capacity
            )));
        }
        let bus = EngineEventBus::new(
            config.event_channel_capacity,
            config.disk.progress_emit_interval,
        );
        let pool = Arc::new(DcPoolCoordinator::new(
            &config,
            Arc::clone(&backend),
            media_pool,
            bus.clone(),
        ));
        let kernel = TransferKernel::new(config.clone(), storage.clone(), Arc::clone(&pool));
        let ntp_offset_ms = match config.app.ntp_server.as_deref() {
            Some(server) => {
                let offset_ms = backend.ntp_offset(server).await?;
                tracing::debug!(offset_ms, "measured SNTP clock offset");
                Some(offset_ms)
            }
            None => None,
        };

        Ok(Self {
            inner: Arc::new(EngineInner {
                config,
                storage,
                secrets,
                backend,
                pool,
                kernel,
                bus,
                root_cancel: CancelToken::new(),
                session_binding: StdMutex::new(None),
                login_commit: RwLock::new(()),
                active_tasks: StdMutex::new(HashMap::new()),
                active_download_paths: StdMutex::new(HashSet::new()),
                active_retry_keys: StdMutex::new(HashSet::new()),
                rewrite_lock: StdMutex::new(()),
                takeout_managers: Mutex::new(Vec::new()),
                ntp_offset_ms,
            }),
        })
    }

    /// Loads any persisted session for `config.app.namespace`, promotes a built-in app profile
    /// from stored credentials, connects a [`GrammersBackend`], and opens an [`EngineHandle`].
    ///
    /// Shuts down the connected backend if opening fails or `cancel` fires.
    pub async fn open_for_namespace(
        mut config: EngineConfig,
        storage: StorageHandle,
        secrets: SecretStore,
        opts: OpenNamespaceOptions,
        cancel: &CancelToken,
    ) -> Result<(Self, Arc<GrammersBackend>), EngineError> {
        let (loaded, revision) = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(EngineError::Canceled),
            res = storage.load_session_with_revision(&secrets, &config.app.namespace) => res?,
        };
        if let Some((_, creds)) = &loaded
            && matches!(config.app.app_profile, AppProfile::Builtin { .. })
            && let Some(profile) =
                AppProfile::from_stored_credentials(creds.app_id, creds.app_hash.as_str())
        {
            config.app.app_profile = profile;
        }
        // Keep the stored application settings for login, but start with
        // fresh peers and session keys if the home DC key is missing.
        let authorized = loaded.filter(|(snapshot, creds)| creds.has_home_dc_key(snapshot.home_dc));
        let peer_owner = authorized.as_ref().and_then(|(_, creds)| creds.user_id);
        let session = match authorized {
            Some((snapshot, _)) => Arc::new(TdlSession::from_snapshot(snapshot)),
            None => {
                if opts.require_auth {
                    return Err(EngineError::AuthError(format!(
                        "not logged in for namespace '{}'; run `tdln login` first",
                        config.app.namespace
                    )));
                }
                if let Some(addr) = config.app.mtproto_endpoint {
                    let s = TdlSession::new(1);
                    s.set_dc_endpoint(1, addr, None, false, false);
                    Arc::new(s)
                } else {
                    Arc::new(TdlSession::default())
                }
            }
        };

        let backend_cfg = config.to_backend_config();
        let connected = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(EngineError::Canceled),
            res = GrammersBackend::connect(session, backend_cfg) => res?,
        };
        let backend = Arc::new(connected);

        let open_fut = async {
            let res = Self::open(
                config.clone(),
                storage.clone(),
                secrets.clone(),
                Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
                Arc::clone(&backend) as Arc<dyn MediaPool>,
            )
            .await;
            match res {
                Ok(eng) => Ok(eng),
                Err(_) if opts.fallback_without_ntp && config.app.ntp_server.is_some() => {
                    let mut fallback = config;
                    fallback.app.ntp_server = None;
                    Self::open(
                        fallback,
                        storage,
                        secrets,
                        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
                        Arc::clone(&backend) as Arc<dyn MediaPool>,
                    )
                    .await
                }
                Err(err) => Err(err),
            }
        };

        let res = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(EngineError::Canceled),
            res = open_fut => res,
        };
        match res {
            Ok(engine) => {
                engine.bind_session(peer_owner, revision);
                Ok((engine, backend))
            }
            Err(err) => {
                backend.shutdown().await;
                Err(err)
            }
        }
    }

    /// Returns the engine configuration.
    pub fn config(&self) -> &EngineConfig {
        &self.inner.config
    }

    /// Returns the SQLite persistence handle.
    pub fn storage(&self) -> &StorageHandle {
        &self.inner.storage
    }

    /// Returns the OS-keychain / restricted-vault [`SecretStore`].
    pub fn secrets(&self) -> &SecretStore {
        &self.inner.secrets
    }

    /// Returns the underlying [`MtprotoBackend`].
    pub fn backend(&self) -> &Arc<dyn MtprotoBackend> {
        &self.inner.backend
    }

    /// Returns the shared [`DcPoolCoordinator`].
    pub fn pool(&self) -> &Arc<DcPoolCoordinator> {
        &self.inner.pool
    }

    pub(crate) fn bus(&self) -> &EngineEventBus {
        &self.inner.bus
    }

    pub(crate) fn rewrite_lock(&self) -> &StdMutex<()> {
        &self.inner.rewrite_lock
    }

    /// Returns a child [`CancelToken`] linked to the engine's root shutdown token.
    pub fn cancel_token(&self) -> CancelToken {
        self.inner.root_cancel.child_token()
    }

    fn ensure_running(&self) -> Result<(), EngineError> {
        if self.inner.root_cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        Ok(())
    }

    /// Runs startup SQLite/filesystem reconciliation for interrupted tasks and `.part` staging files.
    pub async fn reconcile_on_startup(&self) -> Result<ReconcileReport, EngineError> {
        self.ensure_running()?;
        let lock_path = transfer_lock_path(&self.inner.storage, &self.inner.config);
        let _lock_guard = match try_exclusive_transfer_lock(lock_path).await? {
            ExclusiveTransferLock::Acquired(guard) => guard,
            ExclusiveTransferLock::Contended => {
                tracing::debug!(
                    "skipping startup reconciliation while an active transfer session holds tdln.transfer.lock"
                );
                return Ok(ReconcileReport::default());
            }
        };
        let report = self
            .inner
            .storage
            .reconcile_on_startup(now_unix_ms())
            .await?;
        crate::services::forward::recover_interrupted_clones(self).await?;
        Ok(report)
    }

    /// Subscribes to the bounded [`EngineEvent`] broadcast channel.
    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.inner.bus.subscribe()
    }

    /// Returns a point-in-time snapshot of all tracked tasks and DC pool telemetry
    /// (for UI recovery after `RecvError::Lagged`).
    pub async fn snapshot(&self) -> EngineSnapshot {
        EngineSnapshot {
            tasks: self.inner.bus.task_snapshots(),
            pool: self.inner.pool.telemetry().await,
        }
    }

    /// Returns live DC lane pool & cooldown telemetry.
    pub async fn pool_metrics(&self) -> DcPoolTelemetry {
        self.inner.pool.telemetry().await
    }

    // Only a loaded session or a successful login on this backend can establish ownership.
    pub(crate) fn bind_session(&self, owner: Option<i64>, revision: SessionRevision) {
        *self
            .inner
            .session_binding
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some((owner, revision));
    }

    /// A login on this backend updates storage and the in-memory binding together.
    pub(crate) async fn begin_login_commit(&self) -> RwLockWriteGuard<'_, ()> {
        self.inner.login_commit.write().await
    }

    pub(crate) async fn checked_revision(
        &self,
        ns: &tdl_core::Namespace,
    ) -> Result<SessionRevision, EngineError> {
        let _login = self.inner.login_commit.read().await;
        let current = self.storage().session_revision(ns).await?;
        if ns == &self.config().app.namespace
            && self
                .inner
                .session_binding
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .is_some_and(|(_, loaded)| loaded != &current)
        {
            return Err(EngineError::InvalidInput(format!(
                "session for namespace '{ns}' changed; reopen the account before continuing"
            )));
        }
        Ok(current)
    }

    /// An injected backend can serve several namespaces until a stored
    /// session or login binds it to the configured one.
    pub(crate) fn validate_transfer_namespace(
        &self,
        namespace: &tdl_core::Namespace,
    ) -> Result<(), EngineError> {
        let active = &self.config().app.namespace;
        if namespace != active
            && self
                .inner
                .session_binding
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some()
        {
            return Err(EngineError::InvalidInput(format!(
                "transfer namespace '{namespace}' does not match the open session '{active}'"
            )));
        }
        Ok(())
    }

    /// Checks that the open backend still belongs to the stored session.
    /// Call this before direct backend reads and before displaying their results.
    pub async fn ensure_current_session(&self) -> Result<(), EngineError> {
        if self
            .inner
            .session_binding
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
        {
            self.checked_revision(&self.config().app.namespace).await?;
        }
        Ok(())
    }

    /// Best-effort persistence of peers resolved into the backend session during this process.
    ///
    /// This never fails the caller: errors are logged and swallowed. It is intentionally skipped
    /// for namespaces without an authorized account record.
    pub async fn persist_resolved_peers(&self) {
        let ns = &self.inner.config.app.namespace;
        let owner = self
            .inner
            .session_binding
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|(owner, _)| *owner);
        let Some(owner) = owner else {
            return;
        };
        let snapshot = match self.inner.backend.snapshot_session().await {
            Ok(snapshot) => snapshot,
            Err(err) => {
                tracing::debug!(error = %err, "failed to snapshot session for peer persistence");
                return;
            }
        };
        if snapshot.peers.is_empty() || self.ensure_current_session().await.is_err() {
            return;
        }
        let peers = snapshot.peers.iter().map(CachedPeerRecord::from).collect();
        if let Err(err) = self
            .inner
            .storage
            .upsert_peers_for_account(ns, owner, peers, now_unix_ms())
            .await
        {
            tracing::debug!(error = %err, "failed to persist resolved peers");
        }
    }

    /// Stops new operations and cancels transfers across all clones and range readers.
    /// Finishes active takeout, flushes storage, and closes it when no owner remains.
    pub async fn shutdown(self) -> Result<(), EngineError> {
        self.inner.root_cancel.cancel();
        self.persist_resolved_peers().await;

        // Give in-process tasks a bounded window to unwind after cancellation before
        // finishing takeout and flushing storage.
        let drain_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !self
            .inner
            .active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
            && tokio::time::Instant::now() < drain_deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let takeout_mgrs = std::mem::take(&mut *self.inner.takeout_managers.lock().await);
        for (_, mgr) in takeout_mgrs {
            let _ = mgr.finish(false).await;
        }
        self.inner.storage.flush().await?;
        if let Some(inner) = Arc::into_inner(self.inner) {
            // Drop the kernel's own storage clone before checking whether an
            // independent engine or its caller still owns the shared store.
            let storage = inner.storage.clone();
            drop(inner);
            storage.shutdown_if_last().await?;
        }
        Ok(())
    }

    /// Loads a persisted task belonging to the open account.
    pub async fn get_task(&self, id: TransferId) -> Result<Option<TransferTask>, EngineError> {
        let task = self.inner.storage.get_task(id).await?;
        self.ensure_current_session().await?;
        if let Some(task) = &task {
            self.validate_transfer_namespace(&task.namespace)?;
        }
        Ok(task)
    }

    /// Pauses an active or queued task so it can be resumed later.
    pub async fn pause_task(&self, id: TransferId) -> Result<(), EngineError> {
        self.control_task(id, Some(false), TransferState::Paused, "paused")
            .await
    }

    /// Marks a `Paused` or `Failed` task back to `Queued` so it is eligible for resumption.
    pub async fn resume_task(&self, id: TransferId) -> Result<(), EngineError> {
        self.control_task(id, None, TransferState::Queued, "resumed")
            .await
    }

    /// Permanently cancels a task (transitioning to `Canceled`).
    pub async fn cancel_task(&self, id: TransferId) -> Result<(), EngineError> {
        self.control_task(id, Some(true), TransferState::Canceled, "canceled")
            .await
    }

    async fn control_task(
        &self,
        id: TransferId,
        stop_if_running: Option<bool>,
        to: TransferState,
        reason: &str,
    ) -> Result<(), EngineError> {
        self.ensure_running()?;
        // A registered runner may not have created a row yet.
        let namespace = self.get_task(id).await?.map_or_else(
            || self.config().app.namespace.clone(),
            |task| task.namespace,
        );
        let Some(guard) = self
            .lock_task_for_control(id, stop_if_running, Some(&namespace))
            .await?
        else {
            return Ok(());
        };
        self.set_idle_task_state(id, to, reason, guard, Some(&namespace))
            .await
    }

    /// Permanently cancels a task only if it is idle (neither active in-process nor persisted
    /// in an active state), returning [`EngineError::InvalidState`] if active or completed.
    pub(crate) async fn cancel_idle_task(&self, id: TransferId) -> Result<(), EngineError> {
        let Some(guard) = self.lock_task_for_control(id, None, None).await? else {
            return Ok(());
        };
        self.set_idle_task_state(id, TransferState::Canceled, "canceled", guard, None)
            .await
    }

    /// Coordinates task-control operations against concurrent in-process transfers and idle
    /// transitions on `id`:
    /// - If `id` is `Running` and `stop_if_running` is `Some(terminal)`, signals cancellation
    ///   (recording `CTRL_CANCEL` when `terminal` or `CTRL_PAUSE` otherwise) and returns `Ok(None)`.
    /// - If `id` is `Running` and `stop_if_running` is `None` (`resume_task`), rejects with
    ///   [`EngineError::InvalidState`].
    /// - If `id` is idle, claims an exclusive [`TaskTransitionGuard`] until the DB state update
    ///   completes, preventing concurrent `run_download`/`run_upload` startup races.
    async fn lock_task_for_control(
        &self,
        id: TransferId,
        stop_if_running: Option<bool>,
        namespace: Option<&tdl_core::Namespace>,
    ) -> Result<Option<TaskTransitionGuard>, EngineError> {
        enum Step<'a> {
            LockAccount(&'a tdl_core::Namespace),
            Guard(TaskTransitionGuard),
            Stop(Arc<TaskControl>),
            RejectActive,
            Wait(watch::Receiver<()>),
        }
        let mut locks = None;
        loop {
            let step = {
                let mut tasks = self
                    .inner
                    .active_tasks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                match (tasks.entry(id), namespace) {
                    (Entry::Vacant(_), Some(ns)) if locks.is_none() => Step::LockAccount(ns),
                    (Entry::Vacant(entry), _) => {
                        let (done_tx, done_rx) = watch::channel(());
                        entry.insert(ActiveTaskEntry::Transitioning(done_rx));
                        Step::Guard(TaskTransitionGuard {
                            inner: Arc::clone(&self.inner),
                            task_id: id,
                            done: Some(done_tx),
                            _locks: locks.take(),
                        })
                    }
                    (Entry::Occupied(entry), _) => match entry.get() {
                        ActiveTaskEntry::Running(ctrl) => {
                            if let Some(terminal) = stop_if_running {
                                let req = if terminal { CTRL_CANCEL } else { CTRL_PAUSE };
                                ctrl.requested_control.fetch_max(req, Ordering::AcqRel);
                                Step::Stop(Arc::clone(ctrl))
                            } else {
                                Step::RejectActive
                            }
                        }
                        ActiveTaskEntry::Transitioning(rx) => Step::Wait(rx.clone()),
                    },
                }
            };
            match step {
                Step::LockAccount(ns) => {
                    // Never queue a stop signal behind the same lock the runner
                    // is waiting for. Lock idle rows in recovery's order, then
                    // recheck registration before taking the transition guard.
                    locks = Some(
                        self.acquire_transfer_locks(ns, &self.cancel_token())
                            .await?,
                    );
                }
                Step::Guard(guard) => return Ok(Some(guard)),
                Step::Stop(ctrl) => {
                    ctrl.cancel.cancel();
                    return Ok(None);
                }
                Step::RejectActive => {
                    let state = self
                        .inner
                        .storage
                        .get_task(id)
                        .await?
                        .map(|t| t.state)
                        .filter(|s| s.is_active() || *s == TransferState::Queued)
                        .unwrap_or(TransferState::Running);
                    return Err(EngineError::InvalidState(id, state));
                }
                Step::Wait(mut rx) => {
                    let _ = rx.changed().await;
                }
            }
        }
    }

    /// Moves a task that no transfer in this process is running to `to`, unless it is there.
    /// A persisted active state (`Resolving` / `Running` / `WaitingRateLimit`) is always rejected
    /// with [`EngineError::InvalidState`]: an in-process task is signaled via
    /// `lock_task_for_control`, and a persisted active row with no local runner may belong to
    /// another process — never write it.
    async fn set_idle_task_state(
        &self,
        id: TransferId,
        to: TransferState,
        reason: &str,
        guard: TaskTransitionGuard,
        expected_namespace: Option<&tdl_core::Namespace>,
    ) -> Result<(), EngineError> {
        const MAX_STATE_RETRIES: usize = 8;
        for _ in 0..MAX_STATE_RETRIES {
            let task = self
                .inner
                .storage
                .get_task(id)
                .await?
                .ok_or_else(|| EngineError::NotFound(format!("task {id} not found")))?;
            if let Some(expected) = expected_namespace {
                if &task.namespace != expected {
                    return Err(EngineError::InvalidInput(format!(
                        "task {id} changed namespace"
                    )));
                }
                self.ensure_current_session().await?;
            }
            if task.state == to {
                return Ok(());
            }
            if task.state.is_active() {
                return Err(EngineError::InvalidState(id, task.state));
            }
            let via: &[TransferState] =
                if task.state == TransferState::Failed && to == TransferState::Canceled {
                    &[TransferState::Queued]
                } else if task.can_transition_to(to) {
                    &[]
                } else {
                    return Err(EngineError::InvalidState(id, task.state));
                };
            match self
                .inner
                .kernel
                .persist_transition_if(id, task.state, via, to, Some(reason.to_string()), None)
                .await?
            {
                TaskStateUpdateOutcome::Updated(_) => {
                    // Hold `guard` across `discard_staging` so concurrent restarts, cancellations,
                    // and `shutdown()` wait until `.part` removal and path reservation finish.
                    // The CAS above only ever transitions a non-active row to terminal Canceled,
                    // so it is safe to release staging here.
                    if to == TransferState::Canceled {
                        self.discard_staging(&task, &[]).await;
                    }
                    drop(guard);
                    return Ok(());
                }
                TaskStateUpdateOutcome::StateMismatch(actual) => {
                    if actual == to {
                        return Ok(());
                    }
                    if actual.is_active() {
                        return Err(EngineError::InvalidState(id, actual));
                    }
                }
            }
        }
        let current = self
            .inner
            .storage
            .get_task(id)
            .await?
            .map_or(TransferState::Canceled, |t| t.state);
        Err(EngineError::InvalidState(id, current))
    }

    pub(crate) fn acquire_retry_key(
        &self,
        key: String,
        det_id: TransferId,
    ) -> Result<RetryKeyGuard, EngineError> {
        let mut keys = self
            .inner
            .active_retry_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !keys.insert(key.clone()) {
            return Err(EngineError::InvalidInput(format!(
                "task {det_id} already has an active transfer in progress"
            )));
        }
        Ok(RetryKeyGuard {
            inner: Arc::clone(&self.inner),
            key,
        })
    }

    pub(crate) fn is_task_active_in_process(&self, task_id: TransferId) -> bool {
        self.inner
            .active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&task_id)
    }

    pub(crate) fn is_download_path_active(&self, path: &std::path::Path) -> bool {
        self.inner
            .active_download_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&dest_collision_key(path))
    }

    /// Cooperatively cancels all active in-flight transfers.
    ///
    /// Only the transfers running at the time of the call are canceled: the engine stays usable,
    /// so transfers started afterwards run normally. [`Self::shutdown`] is what stops the engine.
    pub fn cancel_all(&self) {
        let controls: Vec<Arc<TaskControl>> = self
            .inner
            .active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter_map(|entry| match entry {
                ActiveTaskEntry::Running(ctrl) => Some(Arc::clone(ctrl)),
                ActiveTaskEntry::Transitioning(_) => None,
            })
            .collect();
        for ctrl in controls {
            ctrl.cancel.cancel();
        }
    }

    /// Acquires an RAII [`TakeoutLease`] for `config`, cooperatively handling `TAKEOUT_INIT_DELAY_X`.
    pub async fn acquire_takeout(
        &self,
        config: TakeoutConfig,
        cancel: &CancelToken,
    ) -> Result<TakeoutLease, EngineError> {
        let mgr = {
            let mut guard = self.inner.takeout_managers.lock().await;
            self.ensure_running()?;
            if let Some((_, existing_mgr)) = guard.iter().find(|(cfg, _)| *cfg == config) {
                Arc::clone(existing_mgr)
            } else {
                let m = Arc::new(TakeoutManager::new(
                    Arc::clone(&self.inner.backend),
                    config.clone(),
                    self.inner.bus.clone(),
                ));
                guard.push((config, Arc::clone(&m)));
                m
            }
        };
        self.run_service(cancel, |cancel| async move { mgr.acquire(&cancel).await })
            .await
    }

    /// Acquires a [`TakeoutLease`] using the engine's configured (or default) takeout policy
    /// when `enabled` is true.
    pub(crate) async fn acquire_optional_takeout(
        &self,
        enabled: bool,
        cancel: &CancelToken,
    ) -> Result<Option<TakeoutLease>, EngineError> {
        if !enabled {
            return Ok(None);
        }
        let cfg = self.config().takeout.clone().unwrap_or_default();
        Ok(Some(self.acquire_takeout(cfg, cancel).await?))
    }

    /// Opens a bounded byte-range reader over `MediaPool` for an allowlisted [`ServeMediaEntry`],
    /// reading through the `takeout_id` session if given.
    pub fn open_serve_reader_with_options(
        &self,
        entry: ServeMediaEntry,
        takeout_id: Option<TakeoutSessionId>,
    ) -> ServeMediaRangeReader {
        ServeMediaRangeReader::new(
            entry,
            Arc::clone(&self.inner.pool),
            takeout_id,
            self.cancel_token(),
        )
    }
}
