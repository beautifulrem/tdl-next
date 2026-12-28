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
use tdl_engine::{CancelToken, EngineEvent, EngineHandle, UpdateNotifier};
use tdl_protocol::GrammersBackend;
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

/// Formats an [`tdl_engine::EngineError`] through the shared plain-language diagnostic view.
pub(super) fn format_engine_error(err: &tdl_engine::EngineError) -> String {
    err.diagnostic().compact()
}

/// Formats a [`tdl_storage::StorageError`] through the shared engine diagnostic view.
pub(super) fn format_storage_error(err: tdl_storage::StorageError) -> String {
    tdl_engine::EngineError::from(err).diagnostic().compact()
}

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
        downloads: Vec::new(),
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
                WorkerUpdate::AccountsLoaded {
                    accounts,
                    namespaces,
                    revisions,
                    error,
                } => {
                    accounts.clear();
                    namespaces.clear();
                    revisions.clear();
                    *error = Some(format!("Could not verify the active session: {err}"));
                }
                WorkerUpdate::DialogsLoaded { dialogs, error, .. } => {
                    dialogs.clear();
                    *error = Some(format!(
                        "Could not verify the active session: {}",
                        format_engine_error(&err)
                    ));
                }
                WorkerUpdate::ChatMediaLoaded {
                    topics,
                    messages,
                    error,
                    ..
                } => {
                    topics.clear();
                    messages.clear();
                    *error = Some(format!(
                        "Could not verify the active session: {}",
                        format_engine_error(&err)
                    ));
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
                message: format!(
                    "Could not verify the active session: {}",
                    format_engine_error(&err)
                ),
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
    // Includes jobs still waiting for the engine to claim a transfer.
    downloads: Vec<tokio::task::AbortHandle>,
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

    fn spawn_download<F, Fut>(&mut self, f: F)
    where
        F: FnOnce(Ctx) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.downloads.retain(|job| !job.is_finished());
        self.downloads.push(self.tasks.spawn(f(self.ctx.clone())));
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

    async fn has_pending_downloads(&self) -> bool {
        self.downloads.iter().any(|job| !job.is_finished())
            || self
                .ctx
                .engine
                .snapshot()
                .await
                .tasks
                .iter()
                .any(|t| t.state.is_active())
    }

    async fn on_command(&mut self, cmd: UiCommand) -> ControlFlow<()> {
        match cmd {
            UiCommand::Quit => return ControlFlow::Break(()),
            UiCommand::RefreshTasks => self.request_refresh(),
            UiCommand::RefreshAll => self.refresh_all(),
            UiCommand::SwitchNamespace(ns) => return self.switch_namespace(ns).await,
            UiCommand::OpenForSignIn(ns) => {
                // A shortcut must not tear down queued or running work merely
                // to find out whether the destination is available for login.
                if self.has_pending_downloads().await {
                    self.ctx
                        .send(WorkerUpdate::NamespaceSwitchFailed {
                            requested: ns,
                            active_namespace: self.ctx.ns.clone(),
                            message: "Finish or pause current transfers before adding an account."
                                .into(),
                        })
                        .await;
                    self.refresh_all();
                } else {
                    return self.switch_namespace(ns).await;
                }
            }
            UiCommand::PauseTask(id) => self.spawn_task_control(id, TaskControlAction::Pause),
            UiCommand::ResumeTask(id) => {
                let ticket = self.ctx.task_ops.enqueue(id);
                let dl_cancel = self.ctx.ns_cancel.child_token();
                self.spawn_download(move |c| commands::resume_task(c, ticket, dl_cancel, id));
            }
            UiCommand::CancelTask(id) => self.spawn_task_control(id, TaskControlAction::Cancel),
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
                self.spawn(move |c| async move {
                    queries::load_chat_media(&c, peer, is_forum, before).await
                });
            }
            UiCommand::StartMediaDownload {
                peer_title,
                message,
            } => {
                let dl_dir = self.download_dir.clone();
                let dl_cancel = self.ctx.ns_cancel.child_token();
                self.spawn_download(move |c| {
                    commands::start_media_download(c, dl_dir, dl_cancel, peer_title, message)
                });
            }
            UiCommand::RefreshNetworkMetrics => self.refresh_network(false),
            UiCommand::RefreshNetworkDiagnostics => self.refresh_network(true),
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
            UiCommand::ClearProfile {
                req_id,
                namespace,
                revision,
            } => {
                return self.clear_profile(req_id, namespace, revision).await;
            }
            UiCommand::Logout(ns) => return self.logout(ns, None).await,
            UiCommand::LogoutSession {
                namespace,
                revision,
            } => {
                return self.logout(Some(namespace), Some(revision)).await;
            }
            UiCommand::InstallUpdate { version } => self.install_update(version),
            UiCommand::SkipUpdate { version } => self.skip_update(version),
        }
        ControlFlow::Continue(())
    }

    fn refresh_all(&mut self) {
        self.spawn(|c| async move {
            c.send_snapshot().await;
            refresh_tasks_and_history(&c).await;
            refresh_accounts(&c).await;
        });
    }
    fn refresh_network(&mut self, diagnostics: bool) {
        // Transfers in other processes only report progress through storage.
        self.request_refresh();
        if diagnostics {
            let ntp = self.ntp.clone();
            self.spawn(move |c| async move {
                refresh_network(&c, ntp.as_deref()).await;
            });
        } else {
            self.spawn(|c| async move {
                refresh_network_metrics(&c).await;
            });
        }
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
                Err(err) => (
                    true,
                    format!("{err_verb} '{name}' failed: {}", format_engine_error(&err)),
                ),
            };
            c.banner(is_error, message).await;
            refresh_tasks_and_history(&c).await;
        });
    }

    async fn run(mut self, mut cmd_rx: mpsc::Receiver<UiCommand>, initial_view: TuiView) {
        // Initial startup reconciliation + data load in background so first frame never blocks.
        {
            let ntp = self.ntp.clone();
            self.spawn(move |c| async move {
                if let Err(err) = c.engine.reconcile_on_startup().await {
                    c.banner(
                        true,
                        format!(
                            "Startup reconciliation warning: {}",
                            format_engine_error(&err)
                        ),
                    )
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
            let result = tokio::select! {
                _ = self.cancel.cancelled() => {
                    break;
                }
                _ = self.ctx.session_recheck.notified() => {
                    self.ctx.confirm_session_change().await;
                    continue;
                }
                ev_res = self.events.recv() => {
                    if self.on_event(ev_res).await.is_break() {
                        break;
                    }
                    continue;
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
                    continue;
                }
                Some(result) = self.tasks.join_next(), if !self.tasks.is_empty() => result,
                Some(result) = self.update_tasks.join_next(), if !self.update_tasks.is_empty() => result,
            };
            if result.is_err() {
                self.ctx
                    .banner(true, "A background task stopped unexpectedly.".into())
                    .await;
            }
        }

        self.ctx.ns_cancel.cancel();
        quiesce_worker_tasks(&mut self.tasks, &self.ctx, EXIT_DRAIN, None).await;
        if let Some(sb) = self.managed_backend {
            sb.shutdown().await;
        }
    }
}

enum TaskControlAction {
    Pause,
    Cancel,
}

/// How long to drain background tasks when the worker exits. A cancelled download settles within milliseconds;
/// a hung Telegram read would otherwise hold quitting up for the whole drain.
pub(crate) const EXIT_DRAIN: Duration = Duration::from_millis(200);

async fn quiesce_worker_tasks(
    bg_tasks: &mut JoinSet<()>,
    ctx: &Ctx,
    drain: Duration,
    cancel: Option<&CancelToken>,
) {
    ctx.engine.persist_resolved_peers().await;
    ctx.engine.cancel_all();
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
    if let Err(err) = ctx.storage.flush().await
        && !ctx.tx.is_closed()
    {
        ctx.banner(
            true,
            format!(
                "Could not save pending changes: {}",
                format_storage_error(err)
            ),
        )
        .await;
    }
}

#[cfg(test)]
mod tests;
