use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use tdl_core::{ExprEnvKind, Namespace, TransferId, TransferState, TransferTask};
use tdl_protocol::{CodeToken, MediaPool, MtprotoBackend, TakeoutConfig, TakeoutSessionId};
use tdl_storage::{
    MigrationReport, ReconcileReport, SecretStore, StorageHandle, TransferHistoryEntry,
};
use tokio::sync::{Mutex, RwLock, broadcast};

use crate::cancel::CancelToken;
use crate::config::EngineConfig;
use crate::error::EngineError;
use crate::events::{DcPoolTelemetry, EngineEvent, EngineEventBus, EngineSnapshot};
use crate::pool::DcPoolCoordinator;
use crate::scheduler::{
    KernelDownloadRequest, KernelDownloadResult, KernelUploadRequest, TransferKernel,
    UploadedFileHandle, now_unix_ms,
};
use crate::serve_stream::{ServeAllowlist, ServeMediaEntry, ServeMediaRangeReader};
use crate::services::account::{AccountSummary, LogoutSummary};
use crate::services::auth::{
    AuthSessionInfo, LoginStepOutcome, QrStepOutcome, TdataAccountSelector, TdataImportOptions,
    TdataImportOutcome, TdataInspection, TwoFactorChallenge,
};
use crate::services::chat::{
    ChatDialogRecord, ChatExportOptions, ChatExportSummary, ChatUsersOptions, ChatUsersSummary,
};
use crate::services::dl::{DownloadOptions, DownloadSummary, ServeSession};
use crate::services::doctor::DoctorReport;
use crate::services::forward::{ForwardOptions, ForwardSummary};
use crate::services::migrate::{BackupOptions, BackupSummary, MigrateOptions, RecoverOptions};
use crate::services::up::{UploadOptions, UploadSummary};
use crate::services::update::{UpdateApplyResult, UpdateCheckResult, UpdateOptions};
use crate::takeout::{TakeoutLease, TakeoutManager};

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
    active_tasks: RwLock<HashMap<TransferId, Arc<TaskControl>>>,
    takeout_manager: Mutex<Option<(TakeoutConfig, Arc<TakeoutManager>)>>,
    ntp_offset_ms: AtomicI64,
    ntp_synced: AtomicBool,
}

impl std::fmt::Debug for EngineInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineInner")
            .field("namespace", &self.config.app.namespace)
            .finish()
    }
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
        let should_sync_ntp = config.app.ntp_server.is_some();

        let handle = Self {
            inner: Arc::new(EngineInner {
                config,
                storage,
                secrets,
                backend,
                pool,
                kernel,
                bus,
                root_cancel: CancelToken::new(),
                active_tasks: RwLock::new(HashMap::new()),
                takeout_manager: Mutex::new(None),
                ntp_offset_ms: AtomicI64::new(0),
                ntp_synced: AtomicBool::new(false),
            }),
        };

        if should_sync_ntp {
            handle.sync_ntp_offset().await?;
        }

        Ok(handle)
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
                "skipping startup reconciliation while an active transfer session holds tdl.transfer.lock"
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

    /// Cancels active transfers, finishes any active takeout session, flushes storage,
    /// and shuts down storage if this is the last handle.
    pub async fn shutdown(self) -> Result<(), EngineError> {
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
        if let Some(ctrl) = self.inner.active_tasks.read().await.get(&id).cloned() {
            ctrl.force_cancel_terminal.store(false, Ordering::Release);
            ctrl.cancel.cancel();
            return Ok(());
        }
        let task = self
            .inner
            .storage
            .get_task(id)
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("task {id} not found")))?;
        if task.state == TransferState::Paused {
            return Ok(());
        }
        if !task.can_transition_to(TransferState::Paused) {
            return Err(EngineError::InvalidState(id, task.state));
        }
        let now_ms = now_unix_ms();
        self.inner
            .storage
            .update_task_state(
                id,
                TransferState::Paused,
                Some("paused".into()),
                None,
                now_ms,
            )
            .await?;
        self.inner.bus.emit(EngineEvent::TaskStateChanged {
            task_id: id,
            from: Some(task.state),
            to: TransferState::Paused,
            reason: Some("paused".into()),
            at_ms: now_ms,
        });
        Ok(())
    }

    /// Marks a `Paused` or `Failed` task back to `Queued` so it is eligible for resumption.
    pub async fn resume_task(&self, id: TransferId) -> Result<(), EngineError> {
        let task = self
            .inner
            .storage
            .get_task(id)
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("task {id} not found")))?;
        if task.state == TransferState::Queued {
            return Ok(());
        }
        if !task.can_transition_to(TransferState::Queued) {
            return Err(EngineError::InvalidState(id, task.state));
        }
        let now_ms = now_unix_ms();
        self.inner
            .storage
            .update_task_state(id, TransferState::Queued, None, None, now_ms)
            .await?;
        self.inner.bus.emit(EngineEvent::TaskStateChanged {
            task_id: id,
            from: Some(task.state),
            to: TransferState::Queued,
            reason: Some("resumed".into()),
            at_ms: now_ms,
        });
        Ok(())
    }

    /// Permanently cancels a task (transitioning to `Canceled`).
    pub async fn cancel_task(&self, id: TransferId) -> Result<(), EngineError> {
        if let Some(ctrl) = self.inner.active_tasks.read().await.get(&id).cloned() {
            ctrl.force_cancel_terminal.store(true, Ordering::Release);
            ctrl.cancel.cancel();
            return Ok(());
        }
        let task = self
            .inner
            .storage
            .get_task(id)
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("task {id} not found")))?;
        if task.state == TransferState::Canceled {
            return Ok(());
        }
        if !task.can_transition_to(TransferState::Canceled) {
            return Err(EngineError::InvalidState(id, task.state));
        }
        let now_ms = now_unix_ms();
        self.inner
            .storage
            .update_task_state(
                id,
                TransferState::Canceled,
                Some("canceled".into()),
                None,
                now_ms,
            )
            .await?;
        self.inner.bus.emit(EngineEvent::TaskStateChanged {
            task_id: id,
            from: Some(task.state),
            to: TransferState::Canceled,
            reason: Some("canceled".into()),
            at_ms: now_ms,
        });
        Ok(())
    }

    /// Cooperatively cancels all active in-flight transfers.
    pub async fn cancel_all(&self) {
        self.inner.root_cancel.cancel();
        let controls: Vec<Arc<TaskControl>> = self
            .inner
            .active_tasks
            .read()
            .await
            .values()
            .cloned()
            .collect();
        for ctrl in controls {
            ctrl.cancel.cancel();
        }
    }

    /// Executes a kernel download with cooperative cancellation and persistent `.part` / bitmap tracking.
    pub async fn run_download(
        &self,
        mut req: KernelDownloadRequest,
        cancel: CancelToken,
    ) -> Result<KernelDownloadResult, EngineError> {
        let task_id = req.task_id.unwrap_or_default();
        req.task_id = Some(task_id);

        let task_cancel = self.inner.root_cancel.child_token();
        let ctrl = Arc::new(TaskControl {
            cancel: task_cancel.clone(),
            force_cancel_terminal: AtomicBool::new(false),
        });
        self.inner
            .active_tasks
            .write()
            .await
            .insert(task_id, Arc::clone(&ctrl));

        let forward_cancel = tokio::spawn({
            let caller = cancel.clone();
            let tc = task_cancel.clone();
            async move {
                caller.cancelled().await;
                tc.cancel();
            }
        });

        let res = self.inner.kernel.execute_download(req, task_cancel).await;
        forward_cancel.abort();
        self.inner.active_tasks.write().await.remove(&task_id);

        if matches!(res, Err(EngineError::Canceled)) {
            self.finalize_forced_cancel(task_id, &ctrl).await;
        }
        res
    }

    /// Executes a kernel chunked upload with streaming bounded disk reads and persistent progress.
    pub async fn run_upload(
        &self,
        mut req: KernelUploadRequest,
        cancel: CancelToken,
    ) -> Result<UploadedFileHandle, EngineError> {
        let task_id = req.task_id.unwrap_or_default();
        req.task_id = Some(task_id);

        let task_cancel = self.inner.root_cancel.child_token();
        let ctrl = Arc::new(TaskControl {
            cancel: task_cancel.clone(),
            force_cancel_terminal: AtomicBool::new(false),
        });
        self.inner
            .active_tasks
            .write()
            .await
            .insert(task_id, Arc::clone(&ctrl));

        let forward_cancel = tokio::spawn({
            let caller = cancel.clone();
            let tc = task_cancel.clone();
            async move {
                caller.cancelled().await;
                tc.cancel();
            }
        });

        let res = self.inner.kernel.execute_upload(req, task_cancel).await;
        forward_cancel.abort();
        self.inner.active_tasks.write().await.remove(&task_id);

        if matches!(res, Err(EngineError::Canceled)) {
            self.finalize_forced_cancel(task_id, &ctrl).await;
        }
        res
    }

    async fn finalize_forced_cancel(&self, task_id: TransferId, ctrl: &TaskControl) {
        if ctrl.force_cancel_terminal.load(Ordering::Acquire)
            && let Ok(Some(t)) = self.inner.storage.get_task(task_id).await
            && !t.state.is_terminal()
        {
            let now_ms = now_unix_ms();
            let _ = self
                .inner
                .storage
                .update_task_state(
                    task_id,
                    TransferState::Canceled,
                    Some("canceled".into()),
                    None,
                    now_ms,
                )
                .await;
            self.inner.bus.emit(EngineEvent::TaskStateChanged {
                task_id,
                from: Some(t.state),
                to: TransferState::Canceled,
                reason: Some("canceled".into()),
                at_ms: now_ms,
            });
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

    /// Opens a bounded byte-range reader over `MediaPool` for an allowlisted [`ServeMediaEntry`].
    pub fn open_serve_reader(&self, entry: ServeMediaEntry) -> ServeMediaRangeReader {
        ServeMediaRangeReader::new(entry, Arc::clone(&self.inner.pool))
    }

    /// Opens a bounded byte-range reader over `MediaPool` for an allowlisted [`ServeMediaEntry`]
    /// with explicit takeout session and per-reader cache capacity options.
    pub fn open_serve_reader_with_options(
        &self,
        entry: ServeMediaEntry,
        takeout_id: Option<TakeoutSessionId>,
        cache_cap_bytes: usize,
    ) -> ServeMediaRangeReader {
        ServeMediaRangeReader::with_options(
            entry,
            Arc::clone(&self.inner.pool),
            takeout_id,
            cache_cap_bytes,
        )
    }

    /// Returns Go-compatible `-` introspection field descriptions for `kind`.
    pub fn introspect_fields(kind: ExprEnvKind) -> String {
        crate::services::introspect_fields(kind)
    }

    /// Executes the headless `dl` pipeline (URLs, JSON exports, `--group`, filters, templates,
    /// `--rewrite-ext`, post-rewrite `--skip-same`, `--continue`/`--restart`, takeout).
    pub async fn submit_download(
        &self,
        opts: DownloadOptions,
        cancel: CancelToken,
    ) -> Result<DownloadSummary, EngineError> {
        let _transfer_lock = acquire_shared_transfer_lock(transfer_lock_path(
            &self.inner.storage,
            &self.inner.config,
        ))
        .await?;
        crate::services::dl::submit_download(self, opts, cancel).await
    }

    /// Resolves `dl` sources into a strict [`ServeAllowlist`] and [`ServeMediaEntry`] list for `tdl-serve`.
    pub async fn prepare_serve_stream(
        &self,
        sources: &[String],
        takeout: bool,
        cancel: &CancelToken,
    ) -> Result<(ServeAllowlist, Vec<ServeMediaEntry>), EngineError> {
        crate::services::dl::prepare_serve_stream(self, sources, takeout, cancel).await
    }

    /// Resolves `dl` sources into a [`ServeSession`], retaining any active [`TakeoutLease`] for `tdl-serve`.
    pub async fn prepare_serve_session(
        &self,
        sources: &[String],
        takeout: bool,
        cancel: &CancelToken,
    ) -> Result<ServeSession, EngineError> {
        crate::services::dl::prepare_serve_session(self, sources, takeout, cancel).await
    }

    /// Executes the headless `up` pipeline (directory walk, `.thumb` pairing/validation, MP4 metadata,
    /// `--to`/`--caption` expressions, `--group` albums <= 10, idempotency, post-confirm `--rm`).
    pub async fn submit_upload(
        &self,
        opts: UploadOptions,
        cancel: CancelToken,
    ) -> Result<UploadSummary, EngineError> {
        let _transfer_lock = acquire_shared_transfer_lock(transfer_lock_path(
            &self.inner.storage,
            &self.inner.config,
        ))
        .await?;
        crate::services::up::submit_upload(self, opts, cancel).await
    }

    /// Executes the headless `forward` pipeline (`direct` -> `clone` fallback, `--edit`, `--dry-run`,
    /// `--single`, `--desc`, `thread=0` guard, engine-scoped staging with RAII cleanup).
    pub async fn submit_forward(
        &self,
        opts: ForwardOptions,
        cancel: CancelToken,
    ) -> Result<ForwardSummary, EngineError> {
        let _transfer_lock = acquire_shared_transfer_lock(transfer_lock_path(
            &self.inner.storage,
            &self.inner.config,
        ))
        .await?;
        crate::services::forward::submit_forward(self, opts, cancel).await
    }

    /// Lists non-blocked, accessible dialogs with optional `expr` filter and forum topics.
    pub async fn list_chats(
        &self,
        filter_expr: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<Vec<ChatDialogRecord>, EngineError> {
        crate::services::chat::list_chats(self, filter_expr, cancel).await
    }

    /// Streams chat history/replies to an atomic JSON export (`time`/`id`/`last`, `--topic`/`--reply`,
    /// `--with-content`, `--raw`, `--all`, short-batch pagination).
    pub async fn export_chat(
        &self,
        opts: ChatExportOptions,
        cancel: CancelToken,
    ) -> Result<ChatExportSummary, EngineError> {
        crate::services::chat::export_chat(self, opts, &cancel).await
    }

    /// Exports chat/channel participant buckets (`users`, `admins`, `kicked`, `banned`, `bots`),
    /// skipping individual `CHAT_ADMIN_REQUIRED` buckets without failing the export.
    pub async fn export_users(
        &self,
        opts: ChatUsersOptions,
        cancel: CancelToken,
    ) -> Result<ChatUsersSummary, EngineError> {
        crate::services::chat::export_users(self, opts, &cancel).await
    }

    /// Queries the configured `--ntp` SNTP server (if any) and caches the clock offset.
    pub async fn sync_ntp_offset(&self) -> Result<Option<i64>, EngineError> {
        let Some(ref server) = self.inner.config.app.ntp_server else {
            return Ok(None);
        };
        let offset_ms = self.inner.backend.ntp_offset(server).await?;
        self.inner.ntp_offset_ms.store(offset_ms, Ordering::Release);
        self.inner.ntp_synced.store(true, Ordering::Release);
        Ok(Some(offset_ms))
    }

    /// Returns the last synchronized NTP clock offset in milliseconds, if `sync_ntp_offset` ran.
    pub fn ntp_offset_ms(&self) -> Option<i64> {
        self.inner
            .ntp_synced
            .load(Ordering::Acquire)
            .then(|| self.inner.ntp_offset_ms.load(Ordering::Acquire))
    }

    /// Starts phone/SMS code login (`auth.sendCode`, handling `PHONE_MIGRATE_X`).
    pub async fn login_code_start(&self, phone: &str) -> Result<CodeToken, EngineError> {
        crate::services::auth::login_code_start(self, phone).await
    }

    /// Completes phone/SMS code sign-in (`auth.signIn`), persisting on success or returning
    /// a [`TwoFactorChallenge`] when `SESSION_PASSWORD_NEEDED` is signaled.
    pub async fn login_code_complete(
        &self,
        token: &CodeToken,
        code: &str,
    ) -> Result<LoginStepOutcome, EngineError> {
        crate::services::auth::login_code_complete(self, token, code).await
    }

    /// Completes 2FA SRP password verification (`auth.checkPassword`) and persists the session.
    pub async fn login_password(
        &self,
        challenge: &TwoFactorChallenge,
        password: &[u8],
    ) -> Result<AuthSessionInfo, EngineError> {
        crate::services::auth::login_password(self, challenge, password).await
    }

    /// Starts QR login (`auth.exportLoginToken`), following `MigrateTo` and handling 2FA.
    pub async fn login_qr_start(&self, except_ids: &[i64]) -> Result<QrStepOutcome, EngineError> {
        crate::services::auth::login_qr_start(self, except_ids).await
    }

    /// Polls/advances QR login (`auth.exportLoginToken` / `auth.importLoginToken`), persisting on success.
    pub async fn login_qr_step(&self, except_ids: &[i64]) -> Result<QrStepOutcome, EngineError> {
        crate::services::auth::login_qr_step(self, except_ids).await
    }

    /// Inspects a Telegram Desktop `tdata` directory and returns non-secret account summaries.
    pub fn inspect_tdata(
        desktop_path: Option<&Path>,
        passcode: &[u8],
    ) -> Result<TdataInspection, EngineError> {
        crate::services::auth::inspect_tdata(desktop_path, passcode)
    }

    /// Imports a specific Telegram Desktop `tdata` account into the active namespace.
    pub async fn import_tdata_account(
        &self,
        tdata_dir: &Path,
        passcode: &[u8],
        selector: TdataAccountSelector,
        logout_desktop: bool,
    ) -> Result<TdataImportOutcome, EngineError> {
        crate::services::auth::import_tdata_account(
            self,
            tdata_dir,
            passcode,
            selector,
            logout_desktop,
        )
        .await
    }

    /// Auto-discovers or opens `opts.desktop_path` and imports the selected `tdata` account.
    pub async fn import_tdata(
        &self,
        opts: TdataImportOptions,
    ) -> Result<TdataImportOutcome, EngineError> {
        crate::services::auth::import_tdata(self, opts).await
    }

    /// Lists authenticated account namespaces (joined with `SecretStore`).
    pub async fn list_accounts(&self) -> Result<Vec<AccountSummary>, EngineError> {
        crate::services::account::list_accounts(self).await
    }

    /// Logs out a namespace (calling bounded `auth.logOut` when targeting the active namespace)
    /// and purges its local SQLite and `SecretStore` records.
    pub async fn logout(
        &self,
        namespace: Option<&Namespace>,
    ) -> Result<LogoutSummary, EngineError> {
        crate::services::account::logout(self, namespace).await
    }

    /// Migrates legacy Go `tdl` storage (`bolt`, `file`, `data.kv`, `.backup.tdl`) into SQLite + `SecretStore`.
    pub async fn migrate_legacy(
        &self,
        opts: MigrateOptions,
    ) -> Result<MigrationReport, EngineError> {
        crate::services::migrate::migrate_legacy(self, opts).await
    }

    /// Exports all namespaces into a Go-compatible `.backup.tdl` or encrypted `.backup.tdl.enc` archive.
    pub async fn backup(&self, opts: BackupOptions) -> Result<BackupSummary, EngineError> {
        crate::services::migrate::backup(self, opts).await
    }

    /// Restores a `.backup.tdl` or encrypted `.backup.tdl.enc` archive into SQLite + `SecretStore`.
    pub async fn recover(&self, opts: RecoverOptions) -> Result<MigrationReport, EngineError> {
        crate::services::migrate::recover(self, opts).await
    }

    /// Idempotently auto-imports legacy `bolt`/`data.kv` data on startup when storage is empty.
    pub async fn auto_import_legacy_on_startup(
        &self,
    ) -> Result<Option<MigrationReport>, EngineError> {
        crate::services::migrate::auto_import_legacy_on_startup(self).await
    }

    /// Collects secret-free diagnostics across config, SQLite, secrets, legacy sources, pool, NTP, and DCs.
    pub async fn doctor_diagnostics(
        &self,
        ntp_probe: Option<&str>,
    ) -> Result<DoctorReport, EngineError> {
        crate::services::doctor::doctor_diagnostics(self, ntp_probe).await
    }

    /// Checks `beautifulrem/tdl-next` releases (or `TDL_UPDATE_BASE_URL`) for an available update.
    pub async fn check_update(
        &self,
        opts: UpdateOptions,
        cancel: &CancelToken,
    ) -> Result<UpdateCheckResult, EngineError> {
        crate::services::update::check_update(self, opts, cancel).await
    }

    /// Downloads, SHA-256 + Ed25519 verifies, safely extracts, and atomically swaps an update binary.
    pub async fn apply_update(
        &self,
        opts: UpdateOptions,
        cancel: &CancelToken,
    ) -> Result<UpdateApplyResult, EngineError> {
        crate::services::update::apply_update(self, opts, cancel).await
    }
}

#[derive(Debug)]
pub(crate) struct TransferLockGuard {
    _file: std::fs::File,
}

pub(crate) fn transfer_lock_path(
    storage: &StorageHandle,
    config: &EngineConfig,
) -> std::path::PathBuf {
    let db_path = storage.db_path();
    if db_path.as_os_str() != ":memory:"
        && db_path.parent().is_some_and(|p| !p.as_os_str().is_empty())
    {
        db_path.with_file_name("tdl.transfer.lock")
    } else {
        config.app.data_dir.join("tdl.transfer.lock")
    }
}

fn open_transfer_lock_file(lock_path: &Path) -> Result<std::fs::File, EngineError> {
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| EngineError::from_io_with_path(parent.display().to_string(), e))?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(lock_path)
        && (meta.file_type().is_symlink() || meta.is_dir())
    {
        return Err(EngineError::UnsafePath(format!(
            "transfer lock path '{}' must not be a symlink or directory",
            lock_path.display()
        )));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let file = opts
        .open(lock_path)
        .map_err(|e| EngineError::from_io_with_path(lock_path.display().to_string(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(lock_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

pub(crate) async fn acquire_shared_transfer_lock(
    lock_path: std::path::PathBuf,
) -> Result<TransferLockGuard, EngineError> {
    tokio::task::spawn_blocking(move || {
        let file = open_transfer_lock_file(&lock_path)?;
        file.lock_shared()
            .map_err(|e| EngineError::from_io_with_path(lock_path.display().to_string(), e))?;
        Ok(TransferLockGuard { _file: file })
    })
    .await
    .map_err(|e| EngineError::Io(format!("transfer shared lock task panicked: {e}")))?
}

pub(crate) async fn try_exclusive_transfer_lock(
    lock_path: std::path::PathBuf,
) -> Result<Option<TransferLockGuard>, EngineError> {
    tokio::task::spawn_blocking(move || {
        let file = open_transfer_lock_file(&lock_path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(TransferLockGuard { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(EngineError::from_io_with_path(
                lock_path.display().to_string(),
                e,
            )),
        }
    })
    .await
    .map_err(|e| EngineError::Io(format!("transfer exclusive lock task panicked: {e}")))?
}
