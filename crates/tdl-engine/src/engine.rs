use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tdl_core::{AppProfile, Namespace, TransferId, TransferState, TransferTask};
use tdl_protocol::{
    GrammersBackend, MediaPool, MtprotoBackend, TakeoutConfig, TakeoutSessionId, TdlSession,
};
use tdl_storage::{
    CachedPeerRecord, ReconcileReport, SecretStore, StorageHandle, TransferHistoryEntry,
};
use tokio::sync::{Mutex, broadcast};

use crate::CancelToken;
use crate::config::EngineConfig;
use crate::error::EngineError;
use crate::events::{DcPoolTelemetry, EngineEvent, EngineEventBus, EngineSnapshot};
use crate::pool::DcPoolCoordinator;
use crate::scheduler::{TransferKernel, now_unix_ms};
use crate::serve_stream::{ServeMediaEntry, ServeMediaRangeReader};
use crate::takeout::{TakeoutLease, TakeoutManager};
use crate::transfer_lock::{transfer_lock_path, try_exclusive_transfer_lock};
mod services;
mod transfers;

pub(crate) use transfers::{DestCollisionKey, dest_collision_key};

#[derive(Debug)]
struct TaskControl {
    cancel: CancelToken,
    force_cancel_terminal: AtomicBool,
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
    active_tasks: StdMutex<HashMap<TransferId, Arc<TaskControl>>>,
    active_download_paths: StdMutex<HashSet<DestCollisionKey>>,
    takeout_manager: Mutex<Option<(TakeoutConfig, Arc<TakeoutManager>)>>,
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
    /// Retry opening without NTP sync if opening fails while `ntp_server` is set.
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
            Some(server) => Some(backend.ntp_offset(server).await?),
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
                active_tasks: StdMutex::new(HashMap::new()),
                active_download_paths: StdMutex::new(HashSet::new()),
                takeout_manager: Mutex::new(None),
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
        let loaded = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(EngineError::Canceled),
            res = storage.load_session_rehydrated(&secrets, &config.app.namespace) => res?,
        };
        let session = match loaded {
            Some((snapshot, creds)) => {
                if matches!(config.app.app_profile, AppProfile::Builtin { .. })
                    && let Some(profile) =
                        AppProfile::from_stored_credentials(creds.app_id, creds.app_hash.as_str())
                {
                    config.app.app_profile = profile;
                }
                Arc::new(TdlSession::from_snapshot(snapshot))
            }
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
            Ok(engine) => Ok((engine, backend)),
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

    /// Returns a child [`CancelToken`] linked to the engine's root shutdown token.
    pub fn cancel_token(&self) -> CancelToken {
        self.inner.root_cancel.child_token()
    }

    /// Runs startup SQLite/filesystem reconciliation for interrupted tasks and `.part` staging files.
    pub async fn reconcile_on_startup(&self) -> Result<ReconcileReport, EngineError> {
        let lock_path = transfer_lock_path(&self.inner.storage, &self.inner.config);
        let Some(_lock_guard) = try_exclusive_transfer_lock(lock_path).await? else {
            tracing::debug!(
                "skipping startup reconciliation while an active transfer session holds tdln.transfer.lock"
            );
            return Ok(ReconcileReport::default());
        };
        let report = self
            .inner
            .storage
            .reconcile_on_startup(now_unix_ms())
            .await?;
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

    /// Best-effort persistence of peers resolved into the backend session during this process.
    ///
    /// This never fails the caller: errors are logged and swallowed. It is intentionally skipped
    /// for namespaces without an authorized account record.
    pub async fn persist_resolved_peers(&self) {
        let ns = &self.inner.config.app.namespace;
        let authorized = match self.inner.storage.get_namespace(ns).await {
            Ok(Some(record)) => record.user_id.is_some(),
            Ok(None) => false,
            Err(err) => {
                tracing::debug!(error = %err, "failed to inspect namespace before peer persistence");
                false
            }
        };
        if !authorized {
            return;
        }
        let snapshot = match self.inner.backend.snapshot_session().await {
            Ok(snapshot) => snapshot,
            Err(err) => {
                tracing::debug!(error = %err, "failed to snapshot session for peer persistence");
                return;
            }
        };
        if snapshot.peers.is_empty() {
            return;
        }
        let peers = snapshot.peers.iter().map(CachedPeerRecord::from).collect();
        if let Err(err) = self
            .inner
            .storage
            .upsert_peers(ns, peers, now_unix_ms())
            .await
        {
            tracing::debug!(error = %err, "failed to persist resolved peers");
        }
    }

    /// Cancels active transfers, finishes any active takeout session, flushes storage,
    /// and shuts down storage if this is the last handle.
    pub async fn shutdown(self) -> Result<(), EngineError> {
        self.persist_resolved_peers().await;
        self.inner.root_cancel.cancel();
        let takeout_mgr = self
            .inner
            .takeout_manager
            .lock()
            .await
            .as_ref()
            .map(|(_, m)| Arc::clone(m));
        if let Some(mgr) = takeout_mgr {
            let _ = mgr.finish(false).await;
        }
        self.inner.storage.flush().await?;
        if let Ok(inner) = Arc::try_unwrap(self.inner) {
            inner.storage.shutdown().await?;
        }
        Ok(())
    }

    /// Lists persisted tasks filtered optionally by namespace and state.
    pub async fn list_tasks(
        &self,
        ns: Option<&Namespace>,
        state: Option<TransferState>,
    ) -> Result<Vec<TransferTask>, EngineError> {
        Ok(self.inner.storage.list_tasks(ns, state).await?)
    }

    /// Loads a persisted task by ID.
    pub async fn get_task(&self, id: TransferId) -> Result<Option<TransferTask>, EngineError> {
        Ok(self.inner.storage.get_task(id).await?)
    }

    /// Queries transfer history entries for `ns`.
    pub async fn query_history(
        &self,
        ns: &Namespace,
        limit: usize,
    ) -> Result<Vec<TransferHistoryEntry>, EngineError> {
        Ok(self.inner.storage.query_history(ns, limit).await?)
    }

    /// Pauses an active or queued task so it can be resumed later.
    pub async fn pause_task(&self, id: TransferId) -> Result<(), EngineError> {
        if self.stop_active_task(id, false) {
            return Ok(());
        }
        self.set_idle_task_state(id, TransferState::Paused, "paused")
            .await
    }

    /// Marks a `Paused` or `Failed` task back to `Queued` so it is eligible for resumption.
    pub async fn resume_task(&self, id: TransferId) -> Result<(), EngineError> {
        self.set_idle_task_state(id, TransferState::Queued, "resumed")
            .await
    }

    /// Permanently cancels a task (transitioning to `Canceled`).
    pub async fn cancel_task(&self, id: TransferId) -> Result<(), EngineError> {
        if self.stop_active_task(id, true) {
            return Ok(());
        }
        self.set_idle_task_state(id, TransferState::Canceled, "canceled")
            .await
    }

    /// Asks the transfer running `id` in this process to stop, for good when `terminal`.
    /// Returns false when no such transfer runs here.
    fn stop_active_task(&self, id: TransferId, terminal: bool) -> bool {
        let ctrl = {
            let tasks = self
                .inner
                .active_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(ctrl) = tasks.get(&id).cloned() else {
                return false;
            };
            if terminal {
                ctrl.force_cancel_terminal.store(true, Ordering::Release);
            }
            ctrl
        };
        ctrl.cancel.cancel();
        true
    }

    /// Moves a task that no transfer in this process is running to `to`, unless it is there.
    async fn set_idle_task_state(
        &self,
        id: TransferId,
        to: TransferState,
        reason: &str,
    ) -> Result<(), EngineError> {
        let task = self
            .inner
            .storage
            .get_task(id)
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("task {id} not found")))?;
        if task.state == to {
            return Ok(());
        }
        let via: &[TransferState] =
            if task.state == TransferState::Failed && to == TransferState::Canceled {
                &[TransferState::Queued]
            } else if task.can_transition_to(to) {
                &[]
            } else {
                return Err(EngineError::InvalidState(id, task.state));
            };
        self.inner
            .kernel
            .persist_transition(id, task.state, via, to, Some(reason.to_string()), None)
            .await?;
        // An active row with no in-process control may belong to another live process;
        // only unlink after transitioning to terminal Canceled and confirming no in-process
        // download currently holds the staging path.
        if to == TransferState::Canceled && !task.state.is_active() {
            self.discard_staging(&task, &[]).await;
        }
        Ok(())
    }

    /// Cooperatively cancels all active in-flight transfers.
    ///
    /// Only the transfers running at the time of the call are canceled: the engine stays usable,
    /// so transfers started afterwards run normally. [`Self::shutdown`] is what stops the engine.
    pub async fn cancel_all(&self) {
        let controls: Vec<Arc<TaskControl>> = self
            .inner
            .active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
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
            let mut guard = self.inner.takeout_manager.lock().await;
            match guard.as_ref() {
                Some((existing_cfg, existing_mgr)) if *existing_cfg == config => {
                    Arc::clone(existing_mgr)
                }
                _ => {
                    let m = Arc::new(TakeoutManager::new(
                        Arc::clone(&self.inner.backend),
                        config.clone(),
                        self.inner.bus.clone(),
                    ));
                    *guard = Some((config, Arc::clone(&m)));
                    m
                }
            }
        };
        mgr.acquire(cancel).await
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
        ServeMediaRangeReader::new(entry, Arc::clone(&self.inner.pool), takeout_id)
    }
}
