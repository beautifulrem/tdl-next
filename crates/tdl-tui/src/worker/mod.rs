mod auth;
mod commands;
mod queries;
mod rebind;
mod update;

use std::future::Future;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tdl_core::{AppProfile, Namespace, TransferId};
use tdl_engine::{CancelToken, EngineEvent, EngineHandle, UpdateNotifier, UpdateRoute};
use tdl_protocol::{GrammersBackend, HistoryQuery};
use tdl_storage::StorageHandle;
use tokio::sync::{Notify, broadcast, mpsc};
use tokio::task::JoinSet;

use crate::config::{TuiConfig, TuiView};
use crate::state::{UiCommand, WorkerUpdate, task_name};
use commands::TaskOpGates;
use queries::{
    RefreshGate, RefreshOrder, load_dialogs, refresh_accounts, refresh_network,
    refresh_network_metrics, refresh_tasks_and_history,
};

const CMD_CHANNEL_CAP: usize = 128;
const UPDATE_CHANNEL_CAP: usize = 256;

/// Handle to the non-blocking background TUI worker.
#[derive(Debug)]
pub struct WorkerHandle {
    pub cmd_tx: mpsc::Sender<UiCommand>,
    pub update_rx: mpsc::Receiver<WorkerUpdate>,
    pub join_handle: tokio::task::JoinHandle<()>,
}

/// Spawns the background TUI worker coordinating `EngineHandle`, `StorageHandle`,
/// and `EngineEvent` subscriptions over bounded channels.
pub fn spawn_worker(
    engine: Arc<EngineHandle>,
    storage: StorageHandle,
    config: TuiConfig,
    cancel: CancelToken,
) -> WorkerHandle {
    spawn_worker_with_backend(engine, None, None, storage, config, cancel)
}

/// Spawns the background TUI worker with optional startup `GrammersBackend` lifecycle
/// ownership and preserved `ntp_server` configuration across namespace switches.
pub fn spawn_worker_with_backend(
    engine: Arc<EngineHandle>,
    initial_backend: Option<Arc<GrammersBackend>>,
    ntp_server: Option<String>,
    storage: StorageHandle,
    config: TuiConfig,
    cancel: CancelToken,
) -> WorkerHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel(CMD_CHANNEL_CAP);
    let (update_tx, update_rx) = mpsc::channel(UPDATE_CHANNEL_CAP);

    let base_app_profile = config
        .app_profile
        .unwrap_or_else(|| engine.config().app.app_profile.clone());
    let configured_ntp = ntp_server.or_else(|| engine.config().app.ntp_server.clone());
    let initial_view = config.initial_view;
    let worker = Worker {
        events: engine.subscribe(),
        ctx: Ctx {
            engine,
            storage,
            ns: config.namespace,
            ns_cancel: cancel.child_token(),
            tx: update_tx,
            history_limit: config.history_limit,
            task_ops: Arc::new(TaskOpGates::default()),
            task_refresh: Arc::default(),
            dialog_refresh: Arc::default(),
            diagnostic_refresh: Arc::default(),
            account_refresh: Arc::default(),
            session_recheck: Arc::default(),
        },
        managed_backend: initial_backend,
        download_dir: config.download_dir,
        base_app_profile,
        ntp: configured_ntp,
        tasks: JoinSet::new(),
        refresh: Arc::new(RefreshGate::default()),
        qr_step: Arc::default(),
        update_notifier: config.update_notifier,
        update_tasks: JoinSet::new(),
        cancel,
    };

    let join_handle = tokio::spawn(worker.run(cmd_rx, initial_view));

    WorkerHandle {
        cmd_tx,
        update_rx,
        join_handle,
    }
}

/// The bundle every background task clones for its engine/storage/namespace/update work.
#[derive(Clone)]
pub(super) struct Ctx {
    pub(super) engine: Arc<EngineHandle>,
    pub(super) storage: StorageHandle,
    pub(super) ns: Namespace,
    /// Cancels chat queries and queued transfers before this session is retired.
    ns_cancel: CancelToken,
    pub(super) tx: mpsc::Sender<WorkerUpdate>,
    pub(super) history_limit: usize,
    task_ops: Arc<TaskOpGates>,
    task_refresh: Arc<tokio::sync::Mutex<()>>,
    dialog_refresh: Arc<RefreshOrder>,
    diagnostic_refresh: Arc<RefreshOrder>,
    account_refresh: Arc<RefreshOrder>,
    session_recheck: Arc<Notify>,
}

impl Ctx {
    /// Sends `upd` to the UI. A closed channel means the UI is gone, which the worker loop
    /// notices on its own next send, so tasks ignore the result.
    pub(super) async fn send(&self, mut upd: WorkerUpdate) {
        // A recovery in another process can replace the account while a
        // request is in flight. Check again before publishing private data.
        if matches!(
            &upd,
            WorkerUpdate::AccountsLoaded { .. }
                | WorkerUpdate::TasksLoaded { .. }
                | WorkerUpdate::HistoryLoaded { .. }
                | WorkerUpdate::DialogsLoaded { .. }
                | WorkerUpdate::ChatMediaLoaded { .. }
        ) && let Err(err) = self.engine.ensure_current_session().await
        {
            if matches!(err, tdl_engine::EngineError::InvalidInput(_)) {
                // A local Desktop import may already be replacing the backend.
                // Recheck on the worker after any pending reconnect completes.
                self.session_recheck.notify_one();
                return;
            }
            // Discard unverified results but finish the pending request so the
            // user can retry once storage becomes available again.
            match &mut upd {
                WorkerUpdate::DialogsLoaded { dialogs, error, .. } => {
                    dialogs.clear();
                    *error = Some(format!("Could not verify the active session: {err}"));
                }
                WorkerUpdate::ChatMediaLoaded {
                    topics,
                    messages,
                    error,
                    ..
                } => {
                    topics.clear();
                    messages.clear();
                    *error = Some(format!("Could not verify the active session: {err}"));
                }
                _ => {
                    self.report_session_error(err).await;
                    return;
                }
            }
        }
        let _ = self.tx.send(upd).await;
    }

    async fn confirm_session_change(&self) {
        if let Err(err) = self.engine.ensure_current_session().await {
            self.report_session_error(err).await;
        }
    }

    async fn report_session_error(&self, err: tdl_engine::EngineError) {
        let namespace = self.ns.clone();
        let update = match err {
            tdl_engine::EngineError::InvalidInput(_) => WorkerUpdate::SessionChanged { namespace },
            err => WorkerUpdate::StatusBanner {
                namespace,
                is_error: true,
                message: format!("Could not verify the active session: {err}"),
            },
        };
        let _ = self.tx.send(update).await;
    }

    pub(super) async fn banner(&self, is_error: bool, message: String) {
        self.send(WorkerUpdate::StatusBanner {
            namespace: self.ns.clone(),
            is_error,
            message,
        })
        .await;
    }

    /// Sends the engine's live task progress and pool telemetry.
    pub(super) async fn send_snapshot(&self) {
        let _order = self.task_refresh.lock().await;
        let snap = self.engine.snapshot().await;
        self.send(WorkerUpdate::EngineSnapshot(Box::new(snap)))
            .await;
    }

    async fn resync_progress(&self, events: &mut broadcast::Receiver<EngineEvent>) {
        // Finish older polls before publishing the recovery snapshot. Subscribe
        // first so events arriving during capture are delivered after it.
        let _order = self.task_refresh.lock().await;
        *events = events.resubscribe();
        let snapshot = Box::new(self.engine.snapshot().await);
        self.send(WorkerUpdate::ProgressResync {
            namespace: self.ns.clone(),
            snapshot,
        })
        .await;
    }
}

struct Worker {
    /// The active namespace's engine, storage and update channel, cloned into every task.
    ctx: Ctx,
    managed_backend: Option<Arc<GrammersBackend>>,
    events: broadcast::Receiver<EngineEvent>,
    download_dir: PathBuf,
    base_app_profile: AppProfile,
    ntp: Option<String>,
    tasks: JoinSet<()>,
    refresh: Arc<RefreshGate>,
    qr_step: Arc<tokio::sync::Mutex<()>>,
    update_notifier: Option<UpdateNotifier>,
    /// The release check and install. Kept apart from `tasks` so switching accounts, which
    /// drains and aborts those, never cuts an install off; dropped (aborted) on exit.
    update_tasks: JoinSet<()>,
    cancel: CancelToken,
}

impl Worker {
    fn spawn<F, Fut>(&mut self, f: F)
    where
        F: FnOnce(Ctx) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.tasks.spawn(f(self.ctx.clone()));
    }

    /// Coalesced snapshot + tasks/history refresh shared by the RefreshTasks command, the
    /// TaskAdded/TaskStateChanged event path, and the Lagged recovery path.
    fn request_refresh(&mut self) {
        let c = self.ctx.clone();
        self.refresh.request(&mut self.tasks, move || {
            let c = c.clone();
            async move {
                c.send_snapshot().await;
                refresh_tasks_and_history(&c).await;
            }
        });
    }

    async fn on_event(
        &mut self,
        ev_res: Result<EngineEvent, broadcast::error::RecvError>,
    ) -> ControlFlow<()> {
        match ev_res {
            Ok(ev) => {
                let refresh_needed = matches!(
                    ev,
                    EngineEvent::TaskAdded { .. } | EngineEvent::TaskStateChanged { .. }
                );
                if self
                    .ctx
                    .tx
                    .send(WorkerUpdate::EngineEvent(Box::new(ev)))
                    .await
                    .is_err()
                {
                    return ControlFlow::Break(());
                }
                if refresh_needed {
                    self.request_refresh();
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
                tokio::select! {
                    _ = self.cancel.cancelled() => return ControlFlow::Break(()),
                    _ = self.ctx.resync_progress(&mut self.events) => {}
                }
                self.request_refresh();
            }
            Err(broadcast::error::RecvError::Closed) => {
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }

    async fn on_command(&mut self, cmd: UiCommand) -> ControlFlow<()> {
        match cmd {
            UiCommand::Quit => return ControlFlow::Break(()),
            UiCommand::RefreshTasks => {
                self.request_refresh();
            }
            UiCommand::RefreshAll => {
                self.spawn(|c| async move {
                    c.send_snapshot().await;
                    refresh_tasks_and_history(&c).await;
                    refresh_accounts(&c).await;
                });
            }
            UiCommand::SwitchNamespace(ns) => return self.switch_namespace(ns).await,
            UiCommand::PauseTask(id) => {
                self.spawn_task_control(id, TaskControlAction::Pause);
            }
            UiCommand::ResumeTask(id) => {
                let ticket = self.ctx.task_ops.enqueue(id);
                let dl_cancel = self.ctx.ns_cancel.child_token();
                self.spawn(move |c| commands::resume_task(c, ticket, dl_cancel, id));
            }
            UiCommand::CancelTask(id) => {
                self.spawn_task_control(id, TaskControlAction::Cancel);
            }
            UiCommand::LoadDialogs => {
                self.spawn(|c| async move {
                    load_dialogs(&c).await;
                });
            }
            UiCommand::LoadChatMedia {
                peer,
                is_forum,
                before,
            } => {
                self.load_chat_media(peer, is_forum, before);
            }
            UiCommand::StartMediaDownload {
                peer_title,
                message,
            } => {
                let dl_dir = self.download_dir.clone();
                let dl_cancel = self.ctx.ns_cancel.child_token();
                self.spawn(move |c| {
                    commands::start_media_download(c, dl_dir, dl_cancel, peer_title, message)
                });
            }
            UiCommand::RefreshNetworkMetrics => {
                // Transfers in other processes only report progress through storage.
                self.request_refresh();
                self.spawn(|c| async move {
                    refresh_network_metrics(&c).await;
                });
            }
            UiCommand::RefreshNetworkDiagnostics => {
                self.request_refresh();
                let ntp = self.ntp.clone();
                self.spawn(move |c| async move {
                    refresh_network(&c, ntp.as_deref()).await;
                });
            }
            UiCommand::LoginCodeStart { req_id, phone } => {
                self.spawn_login_code_start(req_id, phone);
            }
            UiCommand::LoginCodeComplete {
                req_id,
                token,
                code,
            } => {
                self.spawn_login_code_complete(req_id, token, code);
            }
            UiCommand::LoginPassword {
                req_id,
                challenge,
                password,
            } => {
                self.spawn_login_password(req_id, challenge, password);
            }
            UiCommand::LoginQrStart { req_id } => {
                self.spawn_qr_step(req_id, true);
            }
            UiCommand::LoginQrStep { req_id, .. } => {
                self.spawn_qr_step(req_id, false);
            }
            UiCommand::InspectTdata {
                req_id,
                path,
                passcode,
            } => {
                self.spawn_inspect_tdata(req_id, path, passcode);
            }
            UiCommand::ImportTdata {
                req_id,
                path,
                passcode,
                account_index,
                inspection,
            } => {
                return self
                    .import_tdata(req_id, path, passcode, account_index, inspection)
                    .await;
            }
            UiCommand::Logout(ns) => return self.logout(ns, None).await,
            UiCommand::LogoutSession {
                namespace,
                revision,
            } => {
                return self.logout(Some(namespace), Some(revision)).await;
            }
            UiCommand::InstallUpdate { version } => self.install_update(version),
            UiCommand::SkipUpdate { version } => {
                if let Some(notifier) = self.update_notifier.clone() {
                    self.update_tasks.spawn(async move {
                        let _ = tokio::task::spawn_blocking(move || notifier.skip(&version)).await;
                    });
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// Installs release `version` in the background, when this copy replaces itself.
    fn install_update(&mut self, version: String) {
        let Some(notifier) = &self.update_notifier else {
            self.spawn_update_failure(version, "self-update is unavailable in this session");
            return;
        };
        if notifier.channel().route(&version) != UpdateRoute::SelfUpdate {
            self.spawn_update_failure(
                version,
                "this installation is managed externally; update via its package manager",
            );
            return;
        }
        self.update_tasks.spawn(update::install_update(
            notifier.app().clone(),
            notifier.current().to_string(),
            version,
            self.ctx.tx.clone(),
            self.cancel.child_token(),
        ));
    }

    fn spawn_update_failure(&mut self, version: String, message: &'static str) {
        let tx = self.ctx.tx.clone();
        self.update_tasks.spawn(async move {
            let _ = tx
                .send(WorkerUpdate::UpdateFailed {
                    version,
                    message: message.to_string(),
                })
                .await;
        });
    }

    fn spawn_task_control(&mut self, id: TransferId, action: TaskControlAction) {
        let ticket = self.ctx.task_ops.enqueue(id);
        self.spawn(move |c| async move {
            let op_guard = ticket.acquire().await;
            let name = match c.engine.get_task(id).await {
                Ok(Some(task)) => task_name(&task),
                _ => id.to_string(),
            };
            let (res, ok_verb, err_verb) = match action {
                TaskControlAction::Pause => {
                    op_guard.cancel_pending_resume();
                    (c.engine.pause_task(id).await, "Paused", "Pause")
                }
                TaskControlAction::Cancel => {
                    let res = c.engine.cancel_task(id).await;
                    op_guard.cancel_pending_resume();
                    (res, "Canceled", "Cancel")
                }
            };
            drop(op_guard);
            let (is_error, message) = match res {
                Ok(()) => (false, format!("{ok_verb} '{name}'")),
                Err(err) => (true, format!("{err_verb} '{name}' failed: {err}")),
            };
            c.banner(is_error, message).await;
            refresh_tasks_and_history(&c).await;
        });
    }

    fn load_chat_media(&mut self, peer: tdl_protocol::PeerRefData, is_forum: bool, before: i32) {
        self.spawn(move |c| async move {
            let (topics, topic_error) = if before == 0 && is_forum {
                match c.engine.list_forum_topics(&peer, &c.ns_cancel).await {
                    Ok(topics) => (topics, None),
                    Err(err) if err.is_canceled() => return,
                    Err(err) => (Vec::new(), Some(err.to_string())),
                }
            } else {
                (Vec::new(), None)
            };
            let query = HistoryQuery {
                offset_id: before,
                limit: 50,
                ..HistoryQuery::default()
            };
            let (messages, error) = match c.engine.get_history(&peer, query, &c.ns_cancel).await {
                Ok(messages) => (messages, None),
                Err(err) if err.is_canceled() => return,
                Err(err) => (Vec::new(), Some(err.to_string())),
            };
            c.send(WorkerUpdate::ChatMediaLoaded {
                before,
                namespace: c.ns.clone(),
                peer,
                topics,
                messages,
                error,
            })
            .await;
            if let Some(err) = topic_error
                && c.engine.ensure_current_session().await.is_ok()
            {
                c.banner(true, format!("Failed to load forum topics: {err}"))
                    .await;
            }
        });
    }

    /// Full data reload after a namespace switch (or a failed switch back to the current one).
    fn spawn_namespace_refresh(&mut self) {
        self.spawn(|c| async move {
            refresh_tasks_and_history(&c).await;
            refresh_network_metrics(&c).await;
            c.send_snapshot().await;
            refresh_accounts(&c).await;
            load_dialogs(&c).await;
        });
    }

    async fn swap_engine_backend(
        &mut self,
        new_eng: Arc<EngineHandle>,
        new_backend: Arc<GrammersBackend>,
    ) {
        if let Some(prev_backend) = self.managed_backend.replace(new_backend) {
            prev_backend.shutdown().await;
        }
        self.events = new_eng.subscribe();
        self.ctx.engine = new_eng;
    }

    /// Rebuilds the engine/backend for `ns` and swaps it in, optionally flushing resolved peers
    /// and quiescing in-flight tasks before the swap.
    pub(super) async fn reconnect_namespace(
        &mut self,
        ns: &Namespace,
        flush_and_quiesce: bool,
    ) -> ControlFlow<(), Result<(), String>> {
        if flush_and_quiesce {
            self.ctx.engine.persist_resolved_peers().await;
            let _ = self.ctx.storage.flush().await;
        }
        match self.build_engine_for(ns).await {
            Ok((new_eng, new_backend)) => {
                if flush_and_quiesce {
                    self.quiesce().await;
                    if self.cancel.is_cancelled() {
                        new_backend.shutdown().await;
                        return ControlFlow::Break(());
                    }
                }
                self.swap_engine_backend(new_eng, new_backend).await;
                ControlFlow::Continue(Ok(()))
            }
            Err(_) if self.cancel.is_cancelled() => ControlFlow::Break(()),
            Err(err) => ControlFlow::Continue(Err(err)),
        }
    }

    async fn switch_namespace(&mut self, ns: Namespace) -> ControlFlow<()> {
        match self.reconnect_namespace(&ns, true).await {
            ControlFlow::Break(()) => return ControlFlow::Break(()),
            ControlFlow::Continue(Ok(())) => {
                self.ctx.ns = ns;
                self.ctx
                    .send(WorkerUpdate::SessionOpened {
                        namespace: self.ctx.ns.clone(),
                    })
                    .await;
                self.spawn_namespace_refresh();
            }
            ControlFlow::Continue(Err(err)) => {
                self.ctx
                    .send(WorkerUpdate::NamespaceSwitchFailed {
                        active_namespace: self.ctx.ns.clone(),
                        message: format!("Failed to switch engine to '{ns}': {err}"),
                        requested: ns,
                    })
                    .await;
                self.spawn_namespace_refresh();
            }
        }
        ControlFlow::Continue(())
    }

    /// Winds down this engine's background work before the engine is replaced.
    pub(super) async fn quiesce(&mut self) {
        std::mem::replace(&mut self.ctx.ns_cancel, self.cancel.child_token()).cancel();
        quiesce_worker_tasks(
            &mut self.tasks,
            &self.ctx.engine,
            &self.ctx.storage,
            QUIESCE_DRAIN,
            Some(&self.cancel),
        )
        .await;
    }
}

impl Worker {
    async fn run(mut self, mut cmd_rx: mpsc::Receiver<UiCommand>, initial_view: TuiView) {
        // Initial startup reconciliation + data load in background so first frame never blocks.
        {
            let ntp = self.ntp.clone();
            self.spawn(move |c| async move {
                if let Err(err) = c.engine.reconcile_on_startup().await {
                    c.banner(true, format!("Startup reconciliation warning: {err}"))
                        .await;
                }
                c.send_snapshot().await;
                refresh_tasks_and_history(&c).await;
                refresh_accounts(&c).await;
                if initial_view == TuiView::Chats {
                    load_dialogs(&c).await;
                } else if initial_view == TuiView::Network {
                    refresh_network(&c, ntp.as_deref()).await;
                }
            });
        }
        if let Some(notifier) = self.update_notifier.clone() {
            self.update_tasks.spawn(update::offer_update(
                notifier,
                self.ctx.tx.clone(),
                self.cancel.child_token(),
            ));
        }

        loop {
            tokio::select! {
                _ = self.cancel.cancelled() => {
                    break;
                }
                _ = self.ctx.session_recheck.notified() => {
                    self.ctx.confirm_session_change().await;
                }
                ev_res = self.events.recv() => {
                    if self.on_event(ev_res).await.is_break() {
                        break;
                    }
                }
                maybe_cmd = cmd_rx.recv() => {
                    match maybe_cmd {
                        None => break,
                        Some(cmd) => {
                            if self.on_command(cmd).await.is_break() {
                                break;
                            }
                        }
                    }
                }
                Some(_) = self.tasks.join_next(), if !self.tasks.is_empty() => {}
                Some(_) = self.update_tasks.join_next(), if !self.update_tasks.is_empty() => {}
            }
        }

        self.ctx.ns_cancel.cancel();
        quiesce_worker_tasks(
            &mut self.tasks,
            &self.ctx.engine,
            &self.ctx.storage,
            EXIT_DRAIN,
            None,
        )
        .await;
        if let Some(sb) = self.managed_backend {
            sb.shutdown().await;
        }
    }
}

enum TaskControlAction {
    Pause,
    Cancel,
}

/// Bounded wait for in-flight tasks to wind down after cancellation before
/// remaining tasks are aborted during a namespace switch or logout.
const QUIESCE_DRAIN: Duration = Duration::from_secs(2);
/// The same wait when the worker exits. A cancelled download settles within milliseconds;
/// a hung Telegram read would otherwise hold quitting up for the whole drain.
pub(crate) const EXIT_DRAIN: Duration = Duration::from_millis(200);

async fn quiesce_worker_tasks(
    bg_tasks: &mut JoinSet<()>,
    engine: &EngineHandle,
    storage: &StorageHandle,
    drain: Duration,
    cancel: Option<&CancelToken>,
) {
    engine.persist_resolved_peers().await;
    engine.cancel_all();
    let drain_tasks = async { while bg_tasks.join_next().await.is_some() {} };
    if let Some(cancel) = cancel {
        let _ = tokio::time::timeout(drain, async {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {}
                () = drain_tasks => {}
            }
        })
        .await;
    } else {
        let _ = tokio::time::timeout(drain, drain_tasks).await;
    }
    bg_tasks.shutdown().await;
    let _ = storage.flush().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tdl_core::AppConfig;
    use tdl_engine::EngineConfig;
    use tdl_storage::{SecretBackendMode, SecretStore};

    fn test_context(engine: EngineHandle) -> (Ctx, mpsc::Receiver<WorkerUpdate>) {
        let (tx, rx) = mpsc::channel(4);
        let ctx = Ctx {
            storage: engine.storage().clone(),
            ns: engine.config().app.namespace.clone(),
            ns_cancel: CancelToken::new(),
            engine: Arc::new(engine),
            tx,
            history_limit: 10,
            task_ops: Arc::default(),
            task_refresh: Arc::default(),
            dialog_refresh: Arc::default(),
            diagnostic_refresh: Arc::default(),
            account_refresh: Arc::default(),
            session_recheck: Arc::default(),
        };
        (ctx, rx)
    }

    #[tokio::test]
    async fn delayed_dialog_error_cannot_replace_a_newer_refresh() {
        #[derive(Default)]
        struct Delayed {
            entered: std::sync::atomic::AtomicBool,
            started: Notify,
            release: Notify,
        }
        #[tdl_protocol::async_trait]
        impl tdl_testkit::InMemHooks for Delayed {
            async fn on_list_dialogs(
                &self,
            ) -> Option<Result<Vec<tdl_protocol::DialogSummary>, tdl_protocol::ProtocolError>>
            {
                if self.entered.swap(true, std::sync::atomic::Ordering::AcqRel) {
                    return Some(Ok(Vec::new()));
                }
                self.started.notify_one();
                self.release.notified().await;
                Some(Err(tdl_protocol::ProtocolError::NotFound(
                    "late error".into(),
                )))
            }
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let hook = Arc::new(Delayed::default());
        let backend = Arc::new(tdl_testkit::InMemBackend::with_hooks(1, hook.clone()));
        let cfg = EngineConfig::from_app_config(AppConfig {
            data_dir: tmp.path().to_owned(),
            ..Default::default()
        })
        .expect("config");
        let storage = StorageHandle::open_in_dir(tmp.path())
            .await
            .expect("storage");
        let secrets =
            SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("secrets");
        let engine = EngineHandle::open(cfg, storage.clone(), secrets, backend.clone(), backend)
            .await
            .expect("engine");
        let (ctx, mut rx) = test_context(engine);
        let mut older = Box::pin(load_dialogs(&ctx));
        tokio::select! {
            _ = hook.started.notified() => {}
            () = older.as_mut() => panic!("first query did not wait"),
        }
        tokio::time::timeout(Duration::from_secs(3), load_dialogs(&ctx))
            .await
            .expect("refresh");
        assert!(matches!(
            rx.try_recv(),
            Ok(WorkerUpdate::DialogsLoaded { error: None, .. })
        ));
        hook.release.notify_one();
        older.await;
        assert!(
            rx.try_recv().is_err(),
            "stale error replaced the newer list"
        );
        storage.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn delayed_clock_probe_cannot_replace_a_newer_diagnostic_report() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let storage = StorageHandle::open_in_dir(tmp.path())
            .await
            .expect("storage");
        let secrets =
            SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("secrets");
        let cluster = tdl_testkit::MockTelegramCluster::start().await;
        let cfg = EngineConfig::from_app_config(AppConfig {
            data_dir: tmp.path().to_owned(),
            mtproto_endpoint: Some(cluster.dc1_primary.addr),
            ..Default::default()
        })
        .expect("config");
        let (engine, backend) = EngineHandle::open_for_namespace(
            cfg,
            storage.clone(),
            secrets,
            Default::default(),
            &CancelToken::new(),
        )
        .await
        .expect("engine");
        let (ctx, mut rx) = test_context(engine);
        let delayed = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = delayed.local_addr().expect("address").to_string();
        let mut older = Box::pin(refresh_network(&ctx, Some(&addr)));
        let mut packet = [0; 64];
        let client = tokio::select! {
            received = delayed.recv_from(&mut packet) => received.expect("first probe").1,
            () = older.as_mut() => panic!("first probe did not wait"),
        };
        let fresh = tdl_testkit::MockNtpServer::start(500).await;
        refresh_network(&ctx, Some(&fresh.addr().to_string())).await;
        let Ok(WorkerUpdate::NetworkDiagnosticsLoaded {
            doctor: Some(report),
            ..
        }) = rx.try_recv()
        else {
            panic!("missing diagnostics");
        };
        assert!(report.ntp.probe_offset_ms.is_some());
        assert!(report.ntp.probe_error.is_none());
        delayed
            .send_to(&[0], client)
            .await
            .expect("late invalid response");
        tokio::time::timeout(Duration::from_secs(5), older)
            .await
            .expect("old probe returned");
        assert!(
            rx.try_recv().is_err(),
            "old probe error replaced the latest report"
        );
        backend.shutdown().await;
        storage.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn late_query_during_desktop_import_does_not_close_the_new_session() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let storage = StorageHandle::open_in_dir(tmp.path())
            .await
            .expect("storage");
        let secrets =
            SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("secrets");
        let cluster = tdl_testkit::MockTelegramCluster::start().await;
        let cancel = CancelToken::new();
        let cfg = EngineConfig::from_app_config(AppConfig {
            data_dir: tmp.path().to_owned(),
            mtproto_endpoint: Some(cluster.dc1_primary.addr),
            ..Default::default()
        })
        .expect("config");
        let open = || {
            EngineHandle::open_for_namespace(
                cfg.clone(),
                storage.clone(),
                secrets.clone(),
                Default::default(),
                &cancel,
            )
        };
        let (old, old_backend) = open().await.expect("signed out");
        let (mut ctx, mut rx) = test_context(old);
        let query = ctx.clone();
        // The import persists the session before reconnecting the worker.
        storage
            .save_session_split_with_proxy(
                &secrets,
                &ctx.ns,
                &AppProfile::desktop(),
                (Some(1001), None),
                &cluster.build_client_session().export_snapshot(),
                100,
            )
            .await
            .expect("save imported session");
        query
            .send(WorkerUpdate::TasksLoaded {
                namespace: ctx.ns.clone(),
                tasks: Vec::new(),
            })
            .await;
        assert!(rx.try_recv().is_err(), "obsolete query published an update");
        let (new, new_backend) = open().await.expect("signed in");
        ctx.engine = Arc::new(new);
        tokio::time::timeout(Duration::from_secs(1), ctx.session_recheck.notified())
            .await
            .expect("queued revision check");
        ctx.confirm_session_change().await;
        assert!(rx.try_recv().is_err(), "the new session is current");
        ctx.engine
            .ensure_current_session()
            .await
            .expect("new session is current");
        old_backend.shutdown().await;
        new_backend.shutdown().await;
        storage.shutdown().await.expect("storage shutdown");
    }
}
