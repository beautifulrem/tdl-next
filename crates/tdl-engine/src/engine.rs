use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tdl_core::{AppProfile, TransferId, TransferState};
use tdl_protocol::{
    GrammersBackend, MediaPool, MtprotoBackend, TakeoutConfig, TakeoutSessionId, TdlSession,
};
use tdl_storage::{CachedPeerRecord, ReconcileReport, SecretStore, SessionRevision, StorageHandle};
use tokio::sync::{Mutex, RwLock, RwLockWriteGuard, broadcast, oneshot, watch};

use crate::CancelToken;
use crate::config::EngineConfig;
use crate::error::EngineError;
use crate::events::{DcPoolTelemetry, EngineEvent, EngineEventBus, EngineSnapshot};
use crate::pool::DcPoolCoordinator;
use crate::scheduler::TransferKernel;
use crate::serve_stream::{ServeMediaEntry, ServeMediaRangeReader};
use crate::takeout::{TakeoutLease, TakeoutManager};
use crate::transfer_lock::{
    ExclusiveTransferLock, transfer_lock_path, try_exclusive_transfer_lock,
};
mod control;
mod retry;
mod services;
mod staging;
#[cfg(test)]
mod tests;
mod transfers;

pub(crate) use crate::disk::{DestCollisionKey, dest_collision_key};
pub(crate) use retry::RetryKeyGuard;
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
            .transfers
            .active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.task_id);
        // Drop the sender AFTER removing from `active_tasks` so woken waiters observe the vacancy.
        drop(self.done.take());
    }
}

#[derive(Default)]
struct TransferRegistry {
    active_tasks: StdMutex<HashMap<TransferId, ActiveTaskEntry>>,
    active_download_paths: StdMutex<HashSet<DestCollisionKey>>,
    active_retry_keys: StdMutex<HashSet<String>>,
    rewrite_lock: StdMutex<()>,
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
    transfers: TransferRegistry,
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
                transfers: TransferRegistry::default(),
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

    /// Address for direct connectivity diagnostics when no endpoint was configured.
    pub async fn home_dc_address(&self) -> Option<std::net::SocketAddr> {
        let backend = self.backend();
        backend
            .dc_options()
            .await
            .ok()?
            .primary_addr(backend.home_dc(), false)
    }

    /// Reopen from the original application profile and the target namespace's binding.
    pub async fn reopen_for_namespace(
        &self,
        namespace: &tdl_core::Namespace,
        profile: &AppProfile,
        ntp_server: Option<String>,
        cancel: &CancelToken,
    ) -> Result<(Self, Arc<GrammersBackend>), EngineError> {
        let mut cfg = self.config().clone();
        cfg.app.namespace = namespace.clone();
        cfg.app.app_profile = profile.clone();
        cfg.app.ntp_server = ntp_server;
        let secrets = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(EngineError::Canceled),
            result = self.secrets().for_namespace(self.storage(),namespace) => result?,
        };
        Self::open_for_namespace(
            cfg,
            self.storage().clone(),
            secrets,
            OpenNamespaceOptions {
                require_auth: false,
                fallback_without_ntp: true,
            },
            cancel,
        )
        .await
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
        &self.inner.transfers.rewrite_lock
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

    /// Unrelated interrupted tasks must not block an otherwise valid transfer.
    pub async fn reconcile_or_warn(&self, reserved: &HashSet<TransferId>) {
        if let Err(error) = self.reconcile_with_reservations(reserved).await {
            tracing::warn!(%error, "startup reconciliation was incomplete");
        }
    }

    /// Runs startup SQLite/filesystem reconciliation for interrupted tasks and `.part` staging files.
    pub async fn reconcile_on_startup(&self) -> Result<ReconcileReport, EngineError> {
        self.reconcile_with_reservations(&HashSet::new()).await
    }

    async fn reconcile_with_reservations(
        &self,
        reserved: &HashSet<TransferId>,
    ) -> Result<ReconcileReport, EngineError> {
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
            .reconcile_with_reservations(tdl_core::now_unix_ms(), reserved)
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

    pub(crate) fn session_owner(&self) -> Option<i64> {
        self.inner
            .session_binding
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|(owner, _)| *owner)
    }

    /// Best-effort persistence of peers resolved into the backend session during this process.
    ///
    /// This never fails the caller: errors are logged and swallowed. It is intentionally skipped
    /// for namespaces without an authorized account record.
    pub async fn persist_resolved_peers(&self) {
        let ns = &self.inner.config.app.namespace;
        let Some(owner) = self.session_owner() else {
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
            .upsert_peers_for_account(ns, owner, peers, tdl_core::now_unix_ms())
            .await
        {
            tracing::debug!(error = %err, "failed to persist resolved peers");
        }
    }

    /// Wait up to `timeout` for in-process transfers and their cancellation writes to settle.
    pub async fn drain_transfers(&self, timeout: Duration) {
        let start = tokio::time::Instant::now();
        while !self
            .inner
            .transfers
            .active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
            && start.elapsed() < timeout
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Stops new operations and cancels transfers across all clones and range readers.
    /// Finishes active takeout, flushes storage, and closes it when no owner remains.
    pub async fn shutdown(self) -> Result<(), EngineError> {
        self.inner.root_cancel.cancel();
        self.persist_resolved_peers().await;
        self.drain_transfers(Duration::from_secs(2)).await;

        let takeout_mgrs = std::mem::take(&mut *self.inner.takeout_managers.lock().await);
        let mut takeout = Ok(());
        for (_, mgr) in takeout_mgrs {
            if let Err(err) = mgr.finish(false).await {
                tracing::warn!(error = %err, "could not finish Takeout during shutdown");
                takeout = takeout.and(Err(err));
            }
        }
        // A failed flush must not skip the final writer drain. Report storage
        // failures first, even if a remote cleanup also failed.
        let flush = self.inner.storage.flush().await;
        if let Some(inner) = Arc::into_inner(self.inner) {
            // Drop the kernel's own storage clone before checking whether an
            // independent engine or its caller still owns the shared store.
            let storage = inner.storage.clone();
            drop(inner);
            let close = storage.shutdown_if_last().await;
            if let (Err(first), Err(last)) = (&flush, &close) {
                return Err(EngineError::Storage(format!(
                    "{first}; shutdown failed: {last}"
                )));
            }
            close?;
        }
        flush?;
        takeout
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
                    self.inner.backend.clone(),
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
