mod commands;
mod queries;
mod rebind;
mod update;

use std::future::Future;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tdl_core::{AppProfile, Namespace, TransferId};
use tdl_engine::{
    AuthSessionInfo, CancelToken, EngineEvent, EngineHandle, TdataAccountSelector,
    TdataImportOptions, UpdateNotifier, UpdateRoute, inspect_tdata,
};
use tdl_protocol::{GrammersBackend, HistoryQuery};
use tdl_storage::StorageHandle;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinSet;

use crate::config::{TuiConfig, TuiView};
use crate::state::{UiCommand, WorkerUpdate, task_name};
use queries::{
    InFlightReset, RefreshGate, load_dialogs, refresh_accounts, refresh_network,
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

    let base_app_profile = engine.config().app.app_profile.clone();
    let configured_ntp = ntp_server.or_else(|| engine.config().app.ntp_server.clone());
    let initial_view = config.initial_view;
    let worker = Worker {
        events: engine.subscribe(),
        ctx: Ctx {
            engine,
            storage,
            ns: config.namespace.clone(),
            tx: update_tx,
            history_limit: config.history_limit,
        },
        managed_backend: initial_backend,
        download_dir: config.download_dir.clone(),
        base_app_profile,
        ntp: configured_ntp,
        tasks: JoinSet::new(),
        refresh: Arc::new(RefreshGate::default()),
        qr_poll_in_flight: Arc::new(AtomicBool::new(false)),
        update_notifier: config.update_notifier.clone(),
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
    pub(super) tx: mpsc::Sender<WorkerUpdate>,
    pub(super) history_limit: usize,
}

impl Ctx {
    /// Sends `upd` to the UI. A closed channel means the UI is gone, which the worker loop
    /// notices on its own next send, so tasks ignore the result.
    pub(super) async fn send(&self, upd: WorkerUpdate) {
        let _ = self.tx.send(upd).await;
    }

    pub(super) async fn banner(&self, is_error: bool, message: String) {
        self.send(WorkerUpdate::StatusBanner { is_error, message })
            .await;
    }

    /// Sends the engine's live task progress and pool telemetry.
    pub(super) async fn send_snapshot(&self) {
        let snap = self.engine.snapshot().await;
        self.send(WorkerUpdate::EngineSnapshot(Box::new(snap)))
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
    qr_poll_in_flight: Arc<AtomicBool>,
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
            Err(broadcast::error::RecvError::Lagged(_)) => self.request_refresh(),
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
                let dl_cancel = self.cancel.child_token();
                self.spawn(move |c| commands::resume_task(c, dl_cancel, id));
            }
            UiCommand::CancelTask(id) => {
                self.spawn_task_control(id, TaskControlAction::Cancel);
            }
            UiCommand::LoadDialogs => {
                self.spawn(|c| async move {
                    load_dialogs(&c).await;
                });
            }
            UiCommand::LoadChatMedia { peer, is_forum } => {
                self.load_chat_media(peer, is_forum);
            }
            UiCommand::StartMediaDownload {
                peer_title,
                message,
            } => {
                let dl_dir = self.download_dir.clone();
                let dl_cancel = self.cancel.child_token();
                self.spawn(move |c| {
                    commands::start_media_download(c, dl_dir, dl_cancel, peer_title, message)
                });
            }
            UiCommand::RefreshNetworkMetrics => {
                self.spawn(|c| async move {
                    refresh_network_metrics(&c).await;
                });
            }
            UiCommand::RefreshNetworkDiagnostics => {
                let ntp = self.ntp.clone();
                self.spawn(move |c| async move {
                    refresh_network(&c, ntp.as_deref()).await;
                });
            }
            UiCommand::LoginCodeStart { phone } => {
                self.spawn_login_code_start(phone);
            }
            UiCommand::LoginCodeComplete { token, code } => {
                self.spawn_login_code_complete(token, code);
            }
            UiCommand::LoginPassword {
                challenge,
                password,
            } => {
                self.spawn_login_password(challenge, password);
            }
            UiCommand::LoginQrStart => {
                self.spawn_qr_step(true);
            }
            UiCommand::LoginQrStep => {
                self.spawn_qr_step(false);
            }
            UiCommand::InspectTdata { path, passcode } => {
                self.spawn(|c| async move {
                    match tokio::task::spawn_blocking(move || {
                        inspect_tdata(path.as_deref(), &passcode)
                    })
                    .await
                    {
                        Ok(Ok(insp)) => c.send(WorkerUpdate::TdataInspected(insp)).await,
                        Ok(Err(err)) => {
                            c.send(WorkerUpdate::AuthFailed {
                                namespace: c.ns.clone(),
                                message: format!("tdata inspect failed: {err}"),
                            })
                            .await;
                        }
                        Err(err) => {
                            c.send(WorkerUpdate::AuthFailed {
                                namespace: c.ns.clone(),
                                message: format!("tdata inspect task failed: {err}"),
                            })
                            .await;
                        }
                    }
                });
            }
            UiCommand::ImportTdata {
                path,
                passcode,
                account_index,
            } => {
                return self.import_tdata(path, passcode, account_index).await;
            }
            UiCommand::Logout(ns) => return self.logout(ns).await,
            UiCommand::InstallUpdate { version } => self.install_update(version),
            UiCommand::SkipUpdate { version } => {
                if let Some(notifier) = &self.update_notifier {
                    notifier.skip(&version);
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// Installs release `version` in the background, when this copy replaces itself.
    fn install_update(&mut self, version: String) {
        let Some(notifier) = &self.update_notifier else {
            let tx = self.ctx.tx.clone();
            self.update_tasks.spawn(async move {
                let _ = tx
                    .send(WorkerUpdate::UpdateFailed {
                        version,
                        message: "self-update is unavailable in this session".to_string(),
                    })
                    .await;
            });
            return;
        };
        if notifier.channel().route(&version) != UpdateRoute::SelfUpdate {
            let tx = self.ctx.tx.clone();
            self.update_tasks.spawn(async move {
                let _ = tx
                    .send(WorkerUpdate::UpdateFailed {
                        version,
                        message: "this installation is managed externally; update via its package manager".to_string(),
                    })
                    .await;
            });
            return;
        }
        self.update_tasks.spawn(update::install_update(
            Arc::clone(&self.ctx.engine),
            notifier.current().to_string(),
            version,
            self.ctx.tx.clone(),
            self.cancel.child_token(),
        ));
    }

    fn spawn_task_control(&mut self, id: TransferId, action: TaskControlAction) {
        self.spawn(move |c| async move {
            let name = match c.storage.get_task(id).await {
                Ok(Some(task)) => task_name(&task),
                _ => id.to_string(),
            };
            let (res, ok_verb, err_verb) = match action {
                TaskControlAction::Pause => (c.engine.pause_task(id).await, "Paused", "Pause"),
                TaskControlAction::Cancel => (c.engine.cancel_task(id).await, "Canceled", "Cancel"),
            };
            let (is_error, message) = match res {
                Ok(()) => (false, format!("{ok_verb} '{name}'")),
                Err(err) => (true, format!("{err_verb} '{name}' failed: {err}")),
            };
            c.banner(is_error, message).await;
            refresh_tasks_and_history(&c).await;
        });
    }

    fn spawn_login_code_start(&mut self, phone: String) {
        self.spawn(move |c| async move {
            let namespace = c.ns.clone();
            let upd = match c.engine.login_code_start(&phone).await {
                Ok(token) => WorkerUpdate::AuthCodeSent { namespace, token },
                Err(err) => WorkerUpdate::AuthFailed {
                    namespace,
                    message: format!("Login code start failed: {err}"),
                },
            };
            c.send(upd).await;
        });
    }

    fn spawn_login_code_complete(
        &mut self,
        token: tdl_protocol::CodeToken,
        code: zeroize::Zeroizing<String>,
    ) {
        self.spawn(move |c| async move {
            match c.engine.login_code_complete(&token, &code).await {
                Ok(tdl_engine::LoginStepOutcome::Success(info)) => signed_in(&c, info).await,
                Ok(tdl_engine::LoginStepOutcome::PasswordRequired(challenge)) => {
                    let namespace = c.ns.clone();
                    c.send(WorkerUpdate::AuthPasswordRequired {
                        namespace,
                        challenge,
                    })
                    .await;
                }
                Err(err) => c.send(login_failed(&c, &err)).await,
            }
        });
    }

    fn spawn_login_password(
        &mut self,
        challenge: tdl_engine::TwoFactorChallenge,
        password: zeroize::Zeroizing<Vec<u8>>,
    ) {
        self.spawn(move |c| async move {
            match c.engine.login_password(&challenge, &password).await {
                Ok(info) => signed_in(&c, info).await,
                Err(err) => c.send(login_failed(&c, &err)).await,
            }
        });
    }

    fn spawn_qr_step(&mut self, is_start: bool) {
        let poll_guard = if is_start {
            None
        } else {
            match self.qr_poll_in_flight.compare_exchange(
                false,
                true,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => Some(InFlightReset(Arc::clone(&self.qr_poll_in_flight))),
                Err(_) => return,
            }
        };
        self.spawn(move |c| async move {
            let _poll_guard = poll_guard;
            let res = c.engine.login_qr_step(&[]).await;
            match res {
                Ok(step) => {
                    let succeeded = matches!(step, tdl_engine::QrStepOutcome::Success(_));
                    let namespace = c.ns.clone();
                    c.send(WorkerUpdate::AuthQrStep { namespace, step }).await;
                    refresh_accounts(&c).await;
                    if succeeded {
                        load_dialogs(&c).await;
                    }
                }
                Err(err) => {
                    let label = if is_start {
                        "QR login start failed"
                    } else {
                        "QR login step failed"
                    };
                    c.send(WorkerUpdate::AuthFailed {
                        namespace: c.ns.clone(),
                        message: format!("{label}: {err}"),
                    })
                    .await;
                }
            }
        });
    }

    fn load_chat_media(&mut self, peer: tdl_protocol::PeerRefData, is_forum: bool) {
        self.spawn(move |c| async move {
            let topics = if is_forum {
                c.engine
                    .backend()
                    .list_forum_topics(&peer)
                    .await
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let query = HistoryQuery {
                limit: 50,
                ..HistoryQuery::default()
            };
            let (messages, error) = match c.engine.backend().get_history(&peer, query).await {
                Ok(messages) => (messages, None),
                Err(err) => (Vec::new(), Some(err.to_string())),
            };
            c.send(WorkerUpdate::ChatMediaLoaded {
                namespace: c.ns.clone(),
                peer,
                topics,
                messages,
                error,
            })
            .await;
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

    async fn switch_namespace(&mut self, ns: Namespace) -> ControlFlow<()> {
        self.ctx.engine.persist_resolved_peers().await;
        let _ = self.ctx.storage.flush().await;
        match self.build_engine_for(&ns).await {
            Ok((new_eng, new_backend)) => {
                self.quiesce().await;
                self.swap_engine_backend(new_eng, new_backend).await;
                self.ctx.ns = ns;
                self.spawn_namespace_refresh();
            }
            Err(_) if self.cancel.is_cancelled() => return ControlFlow::Break(()),
            Err(err) => {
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
    async fn quiesce(&mut self) {
        quiesce_worker_tasks(
            &mut self.tasks,
            &self.ctx.engine,
            &self.ctx.storage,
            QUIESCE_DRAIN,
        )
        .await;
    }

    async fn import_tdata(
        &mut self,
        path: Option<PathBuf>,
        passcode: zeroize::Zeroizing<Vec<u8>>,
        account_index: Option<u32>,
    ) -> ControlFlow<()> {
        let pass_str = zeroize::Zeroizing::new(String::from_utf8_lossy(&passcode).into_owned());
        let import_fut = async {
            if let Some(dir) = path.as_deref()
                && let Some(idx) = account_index
            {
                self.ctx
                    .engine
                    .import_tdata_account(dir, &passcode, TdataAccountSelector::ByIndex(idx), false)
                    .await
            } else {
                let opts = TdataImportOptions {
                    desktop_path: path,
                    passcode: pass_str,
                    account_index,
                    user_id: None,
                    logout_desktop: false,
                };
                self.ctx.engine.import_tdata(opts).await
            }
        };
        let import_res = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return ControlFlow::Break(()),
            res = import_fut => res,
        };
        match import_res {
            Ok(out) => {
                self.ctx.engine.persist_resolved_peers().await;
                let _ = self.ctx.storage.flush().await;
                let mut reconnect_err = None;
                match self.build_engine_for(&self.ctx.ns.clone()).await {
                    Ok((new_eng, new_backend)) => {
                        self.quiesce().await;
                        self.swap_engine_backend(new_eng, new_backend).await;
                    }
                    Err(_) if self.cancel.is_cancelled() => return ControlFlow::Break(()),
                    Err(err) => reconnect_err = Some(err),
                }
                self.ctx.send(WorkerUpdate::TdataImported(out)).await;
                if let Some(err) = reconnect_err {
                    self.ctx
                        .banner(
                            true,
                            format!("Imported tdata, but session reconnect failed: {err}"),
                        )
                        .await;
                }
                self.spawn(|c| async move {
                    refresh_accounts(&c).await;
                    load_dialogs(&c).await;
                });
            }
            Err(err) => {
                self.ctx
                    .send(WorkerUpdate::AuthFailed {
                        namespace: self.ctx.ns.clone(),
                        message: format!("tdata import failed: {err}"),
                    })
                    .await;
            }
        }
        ControlFlow::Continue(())
    }

    async fn logout(&mut self, ns: Option<Namespace>) -> ControlFlow<()> {
        let target_is_active = ns.as_ref().is_none_or(|n| n == &self.ctx.ns);
        if target_is_active {
            self.quiesce().await;
        }
        let temp = if target_is_active {
            None
        } else if let Some(target) = ns.as_ref() {
            self.build_engine_for(target).await.ok()
        } else {
            None
        };
        let (logout_eng, logout_ns) = match &temp {
            Some((e, _)) => (e, None),
            None => (&self.ctx.engine, ns.as_ref()),
        };
        let logout_res = tokio::select! {
            biased;
            () = self.cancel.cancelled() => None,
            res = logout_eng.logout(logout_ns) => Some(res),
        };
        if let Some((temp_eng, temp_backend)) = temp {
            temp_eng.persist_resolved_peers().await;
            temp_backend.shutdown().await;
        }
        let Some(logout_res) = logout_res else {
            return ControlFlow::Break(());
        };
        match logout_res {
            Ok(summary) => {
                let mut reconnect_err = None;
                if target_is_active {
                    match self.build_engine_for(&self.ctx.ns.clone()).await {
                        Ok((new_eng, new_backend)) => {
                            self.swap_engine_backend(new_eng, new_backend).await;
                        }
                        Err(_) if self.cancel.is_cancelled() => {
                            return ControlFlow::Break(());
                        }
                        Err(err) => reconnect_err = Some(err),
                    }
                }
                self.ctx.send(WorkerUpdate::LoggedOut(summary)).await;
                if let Some(err) = reconnect_err {
                    self.ctx
                        .banner(true, format!("Logged out, but session reset failed: {err}"))
                        .await;
                }
                self.spawn(move |c| async move {
                    refresh_accounts(&c).await;
                    if target_is_active {
                        refresh_tasks_and_history(&c).await;
                    }
                });
            }
            Err(err) => {
                self.ctx.banner(true, format!("Logout failed: {err}")).await;
            }
        }
        ControlFlow::Continue(())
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

        quiesce_worker_tasks(
            &mut self.tasks,
            &self.ctx.engine,
            &self.ctx.storage,
            EXIT_DRAIN,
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

/// Publishes a finished sign-in, then loads the signed-in account's list and chats.
async fn signed_in(c: &Ctx, info: AuthSessionInfo) {
    c.send(WorkerUpdate::AuthCompleted(info)).await;
    refresh_accounts(c).await;
    load_dialogs(c).await;
}

fn login_failed(c: &Ctx, err: &tdl_engine::EngineError) -> WorkerUpdate {
    let message = match err {
        tdl_engine::EngineError::AuthError(inner) => format!("Login failed: {inner}"),
        other => format!("Login failed: {other}"),
    };
    WorkerUpdate::AuthFailed {
        namespace: c.ns.clone(),
        message,
    }
}

async fn quiesce_worker_tasks(
    bg_tasks: &mut JoinSet<()>,
    engine: &EngineHandle,
    storage: &StorageHandle,
    drain: Duration,
) {
    engine.persist_resolved_peers().await;
    engine.cancel_all().await;
    let _ = tokio::time::timeout(drain, async {
        while bg_tasks.join_next().await.is_some() {}
    })
    .await;
    bg_tasks.shutdown().await;
    let _ = storage.flush().await;
}
