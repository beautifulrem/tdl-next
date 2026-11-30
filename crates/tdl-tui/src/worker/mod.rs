mod commands;
mod queries;
mod rebind;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tdl_engine::{
    CancelToken, EngineEvent, EngineHandle, TdataAccountSelector, TdataImportOptions, inspect_tdata,
};
use tdl_protocol::{GrammersBackend, HistoryQuery};
use tdl_storage::StorageHandle;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinSet;

use crate::config::{TuiConfig, TuiView};
use crate::state::{UiCommand, WorkerUpdate, task_name};
use queries::{
    load_dialogs, refresh_accounts, refresh_network, refresh_network_metrics,
    refresh_tasks_and_history, spawn_coalesced_tasks_refresh,
};
use rebind::build_engine_for_namespace;

const CMD_CHANNEL_CAP: usize = 128;
const UPDATE_CHANNEL_CAP: usize = 256;

fn scopeguard(flag: Arc<AtomicBool>) -> impl Drop {
    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    Guard(flag)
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

    let join_handle = tokio::spawn(run_worker_loop(
        engine,
        initial_backend,
        ntp_server,
        storage,
        config,
        cancel,
        cmd_rx,
        update_tx,
    ));

    WorkerHandle {
        cmd_tx,
        update_rx,
        join_handle,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_worker_loop(
    mut engine: Arc<EngineHandle>,
    initial_backend: Option<Arc<GrammersBackend>>,
    ntp_server: Option<String>,
    storage: StorageHandle,
    config: TuiConfig,
    cancel: CancelToken,
    mut cmd_rx: mpsc::Receiver<UiCommand>,
    update_tx: mpsc::Sender<WorkerUpdate>,
) {
    let mut active_ns = config.namespace.clone();
    let base_app_profile = engine.config().app.app_profile.clone();
    let configured_ntp = ntp_server.or_else(|| engine.config().app.ntp_server.clone());
    let mut managed_backend: Option<Arc<GrammersBackend>> = initial_backend;
    let mut event_rx = engine.subscribe();
    let mut bg_tasks: JoinSet<()> = JoinSet::new();
    let tasks_refresh_in_flight = Arc::new(AtomicBool::new(false));
    let qr_poll_in_flight = Arc::new(AtomicBool::new(false));

    // Initial startup reconciliation + data load in background so first frame never blocks.
    {
        let eng = Arc::clone(&engine);
        let st = storage.clone();
        let ns = active_ns.clone();
        let ntp = configured_ntp.clone();
        let tx = update_tx.clone();
        let hist_limit = config.history_limit;
        let initial_view = config.initial_view;
        bg_tasks.spawn(async move {
            if let Err(err) = eng.reconcile_on_startup().await {
                let _ = tx
                    .send(WorkerUpdate::StatusBanner {
                        is_error: true,
                        message: format!("Startup reconciliation warning: {err}"),
                    })
                    .await;
            }
            let snap = eng.snapshot().await;
            let _ = tx.send(WorkerUpdate::EngineSnapshot(Box::new(snap))).await;
            refresh_tasks_and_history(&eng, &st, &ns, hist_limit, &tx).await;
            refresh_accounts(&eng, &st, &tx).await;
            if initial_view == TuiView::Chats {
                load_dialogs(&eng, &ns, &tx).await;
            } else if initial_view == TuiView::Network {
                refresh_network(&eng, &ns, ntp.as_deref(), &tx).await;
            }
        });
    }

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                break;
            }
            ev_res = event_rx.recv() => {
                match ev_res {
                    Ok(ev) => {
                        let refresh_needed = matches!(
                            ev,
                            EngineEvent::TaskAdded { .. } | EngineEvent::TaskStateChanged { .. }
                        );
                        if update_tx.send(WorkerUpdate::EngineEvent(Box::new(ev))).await.is_err() {
                            break;
                        }
                        if refresh_needed {
                            spawn_tasks_refresh(
                                &mut bg_tasks,
                                &engine,
                                &storage,
                                &active_ns,
                                config.history_limit,
                                &update_tx,
                            );
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let snap = engine.snapshot().await;
                        if update_tx.send(WorkerUpdate::EngineSnapshot(Box::new(snap))).await.is_err() {
                            break;
                        }
                        spawn_tasks_refresh(
                            &mut bg_tasks,
                            &engine,
                            &storage,
                            &active_ns,
                            config.history_limit,
                            &update_tx,
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        break;
                    }
                }
            }
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                match cmd {
                    UiCommand::Quit => break,
                    UiCommand::RefreshTasks => {
                        spawn_coalesced_tasks_refresh(
                            &mut bg_tasks,
                            &tasks_refresh_in_flight,
                            Arc::clone(&engine),
                            storage.clone(),
                            active_ns.clone(),
                            config.history_limit,
                            update_tx.clone(),
                        );
                    }
                    UiCommand::RefreshAll => {
                        let eng = Arc::clone(&engine);
                        let st = storage.clone();
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        let limit = config.history_limit;
                        bg_tasks.spawn(async move {
                            let snap = eng.snapshot().await;
                            let _ = tx.send(WorkerUpdate::EngineSnapshot(Box::new(snap))).await;
                            refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
                            refresh_accounts(&eng, &st, &tx).await;
                        });
                    }
                    UiCommand::SwitchNamespace(ns) => {
                        engine.persist_resolved_peers().await;
                        let _ = storage.flush().await;
                        match build_engine_for_namespace(
                            engine.config(),
                            &base_app_profile,
                            configured_ntp.as_deref(),
                            &storage,
                            engine.secrets(),
                            &ns,
                            &cancel,
                        )
                        .await
                        {
                            Ok((new_eng, new_backend)) => {
                                quiesce_worker_tasks(&mut bg_tasks, &engine, &storage).await;
                                swap_engine_backend(
                                    &mut managed_backend,
                                    &mut engine,
                                    &mut event_rx,
                                    new_eng,
                                    new_backend,
                                )
                                .await;
                                active_ns = ns;
                                spawn_namespace_refresh(
                                    &mut bg_tasks,
                                    &engine,
                                    &storage,
                                    &active_ns,
                                    config.history_limit,
                                    &update_tx,
                                );
                            }
                            Err(_) if cancel.is_cancelled() => break,
                            Err(err) => {
                                let _ = update_tx
                                    .send(WorkerUpdate::NamespaceSwitchFailed {
                                        active_namespace: active_ns.clone(),
                                        message: format!(
                                            "Failed to switch engine to '{ns}': {err}"
                                        ),
                                    })
                                    .await;
                                spawn_namespace_refresh(
                                    &mut bg_tasks,
                                    &engine,
                                    &storage,
                                    &active_ns,
                                    config.history_limit,
                                    &update_tx,
                                );
                            }
                        }
                    }
                    UiCommand::PauseTask(id) => {
                        spawn_task_control(
                            &mut bg_tasks,
                            &engine,
                            &storage,
                            &active_ns,
                            config.history_limit,
                            &update_tx,
                            id,
                            TaskControlAction::Pause,
                        );
                    }
                    UiCommand::ResumeTask(id) => {
                        let eng = Arc::clone(&engine);
                        let st = storage.clone();
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        let limit = config.history_limit;
                        let dl_cancel = cancel.child_token();
                        bg_tasks.spawn(commands::resume_task(eng, st, ns, tx, limit, dl_cancel, id));
                    }
                    UiCommand::CancelTask(id) => {
                        spawn_task_control(
                            &mut bg_tasks,
                            &engine,
                            &storage,
                            &active_ns,
                            config.history_limit,
                            &update_tx,
                            id,
                            TaskControlAction::Cancel,
                        );
                    }
                    UiCommand::LoadDialogs => {
                        let eng = Arc::clone(&engine);
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        bg_tasks.spawn(async move {
                            load_dialogs(&eng, &ns, &tx).await;
                        });
                    }
                    UiCommand::LoadChatMedia { peer, is_forum } => {
                        let eng = Arc::clone(&engine);
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        bg_tasks.spawn(async move {
                            let topics = if is_forum {
                                eng.backend().list_forum_topics(&peer).await.unwrap_or_default()
                            } else {
                                Vec::new()
                            };
                            let query = HistoryQuery {
                                limit: 50,
                                ..HistoryQuery::default()
                            };
                            match eng.backend().get_history(&peer, query).await {
                                Ok(messages) => {
                                    let _ = tx
                                        .send(WorkerUpdate::ChatMediaLoaded {
                                            namespace: ns,
                                            peer,
                                            topics,
                                            messages,
                                            error: None,
                                        })
                                        .await;
                                }
                                Err(err) => {
                                    let _ = tx
                                        .send(WorkerUpdate::ChatMediaLoaded {
                                            namespace: ns,
                                            peer,
                                            topics,
                                            messages: Vec::new(),
                                            error: Some(err.to_string()),
                                        })
                                        .await;
                                }
                            }
                        });
                    }
                    UiCommand::StartMediaDownload { peer_title, message } => {
                        let eng = Arc::clone(&engine);
                        let st = storage.clone();
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        let limit = config.history_limit;
                        let dl_dir = config.download_dir.clone();
                        let dl_cancel = cancel.child_token();
                        bg_tasks.spawn(commands::start_media_download(
                            eng, st, ns, tx, limit, dl_dir, dl_cancel, peer_title, message,
                        ));
                    }
                    UiCommand::RefreshNetworkMetrics => {
                        let eng = Arc::clone(&engine);
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        bg_tasks.spawn(async move {
                            refresh_network_metrics(&eng, &ns, &tx).await;
                        });
                    }
                    UiCommand::RefreshNetworkDiagnostics => {
                        let eng = Arc::clone(&engine);
                        let ns = active_ns.clone();
                        let ntp = configured_ntp.clone();
                        let tx = update_tx.clone();
                        bg_tasks.spawn(async move {
                            refresh_network(&eng, &ns, ntp.as_deref(), &tx).await;
                        });
                    }
                    UiCommand::LoginCodeStart { phone } => {
                        let eng = Arc::clone(&engine);
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        bg_tasks.spawn(async move {
                            match eng.login_code_start(&phone).await {
                                Ok(token) => {
                                    let _ = tx
                                        .send(WorkerUpdate::AuthCodeSent {
                                            namespace: ns,
                                            token,
                                        })
                                        .await;
                                }
                                Err(err) => {
                                    let _ = tx
                                        .send(WorkerUpdate::AuthFailed {
                                            namespace: ns,
                                            message: format!("Login code start failed: {err}"),
                                        })
                                        .await;
                                }
                            }
                        });
                    }
                    UiCommand::LoginCodeComplete { token, code } => {
                        let eng = Arc::clone(&engine);
                        let st = storage.clone();
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        bg_tasks.spawn(async move {
                            match eng.login_code_complete(&token, &code).await {
                                Ok(tdl_engine::LoginStepOutcome::Success(info)) => {
                                    let _ = tx.send(WorkerUpdate::AuthCompleted(info)).await;
                                    refresh_accounts(&eng, &st, &tx).await;
                                    load_dialogs(&eng, &ns, &tx).await;
                                }
                                Ok(tdl_engine::LoginStepOutcome::PasswordRequired(ch)) => {
                                    let _ = tx
                                        .send(WorkerUpdate::AuthPasswordRequired {
                                            namespace: ns,
                                            challenge: ch,
                                        })
                                        .await;
                                }
                                Err(err) => {
                                    let _ = tx
                                        .send(WorkerUpdate::AuthFailed {
                                            namespace: ns,
                                            message: login_error_message(&err),
                                        })
                                        .await;
                                }
                            }
                        });
                    }
                    UiCommand::LoginPassword { challenge, password } => {
                        let eng = Arc::clone(&engine);
                        let st = storage.clone();
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        bg_tasks.spawn(async move {
                            match eng.login_password(&challenge, &password).await {
                                Ok(info) => {
                                    let _ = tx.send(WorkerUpdate::AuthCompleted(info)).await;
                                    refresh_accounts(&eng, &st, &tx).await;
                                    load_dialogs(&eng, &ns, &tx).await;
                                }
                                Err(err) => {
                                    let _ = tx
                                        .send(WorkerUpdate::AuthFailed {
                                            namespace: ns,
                                            message: login_error_message(&err),
                                        })
                                        .await;
                                }
                            }
                        });
                    }
                    UiCommand::LoginQrStart => {
                        spawn_qr_step(&mut bg_tasks, &engine, &storage, &active_ns, &update_tx, true, &qr_poll_in_flight);
                    }
                    UiCommand::LoginQrStep => {
                        spawn_qr_step(&mut bg_tasks, &engine, &storage, &active_ns, &update_tx, false, &qr_poll_in_flight);
                    }
                    UiCommand::InspectTdata { path, passcode } => {
                        let tx = update_tx.clone();
                        bg_tasks.spawn(async move {
                            match tokio::task::spawn_blocking(move || {
                                inspect_tdata(path.as_deref(), &passcode)
                            })
                            .await
                            {
                                Ok(Ok(insp)) => {
                                    let _ = tx.send(WorkerUpdate::TdataInspected(insp)).await;
                                }
                                Ok(Err(err)) => {
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: true,
                                        message: format!("tdata inspect failed: {err}"),
                                    }).await;
                                }
                                Err(err) => {
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: true,
                                        message: format!("tdata inspect task failed: {err}"),
                                    }).await;
                                }
                            }
                        });
                    }
                    UiCommand::ImportTdata {
                        path,
                        passcode,
                        account_index,
                    } => {
                        let pass_str =
                            zeroize::Zeroizing::new(String::from_utf8_lossy(&passcode).into_owned());
                        let import_fut = async {
                            if let Some(dir) = path.as_deref()
                                && let Some(idx) = account_index
                            {
                                engine
                                    .import_tdata_account(
                                        dir,
                                        &passcode,
                                        TdataAccountSelector::ByIndex(idx),
                                        false,
                                    )
                                    .await
                            } else {
                                let opts = TdataImportOptions {
                                    desktop_path: path,
                                    passcode: pass_str,
                                    account_index,
                                    user_id: None,
                                    logout_desktop: false,
                                };
                                engine.import_tdata(opts).await
                            }
                        };
                        let import_res = tokio::select! {
                            biased;
                            () = cancel.cancelled() => break,
                            res = import_fut => res,
                        };
                        match import_res {
                            Ok(out) => {
                                engine.persist_resolved_peers().await;
                                let _ = storage.flush().await;
                                if let Ok((new_eng, new_backend)) = build_engine_for_namespace(
                                    engine.config(),
                                    &base_app_profile,
                                    configured_ntp.as_deref(),
                                    &storage,
                                    engine.secrets(),
                                    &active_ns,
                                    &cancel,
                                )
                                .await
                                {
                                    quiesce_worker_tasks(&mut bg_tasks, &engine, &storage).await;
                                    swap_engine_backend(
                                        &mut managed_backend,
                                        &mut engine,
                                        &mut event_rx,
                                        new_eng,
                                        new_backend,
                                    )
                                    .await;
                                } else if cancel.is_cancelled() {
                                    break;
                                }
                                let _ = update_tx.send(WorkerUpdate::TdataImported(out)).await;
                                let eng = Arc::clone(&engine);
                                let st = storage.clone();
                                let ns = active_ns.clone();
                                let tx = update_tx.clone();
                                bg_tasks.spawn(async move {
                                    refresh_accounts(&eng, &st, &tx).await;
                                    load_dialogs(&eng, &ns, &tx).await;
                                });
                            }
                            Err(err) => {
                                let _ = update_tx
                                    .send(WorkerUpdate::StatusBanner {
                                        is_error: true,
                                        message: format!("tdata import failed: {err}"),
                                    })
                                    .await;
                            }
                        }
                    }
                    UiCommand::Logout(ns) => {
                        let target_is_active = ns.as_ref().is_none_or(|n| n == &active_ns);
                        if target_is_active {
                            quiesce_worker_tasks(&mut bg_tasks, &engine, &storage).await;
                        }
                        let temp = if target_is_active {
                            None
                        } else if let Some(target) = ns.as_ref() {
                            build_engine_for_namespace(
                                engine.config(),
                                &base_app_profile,
                                configured_ntp.as_deref(),
                                &storage,
                                engine.secrets(),
                                target,
                                &cancel,
                            )
                            .await
                            .ok()
                        } else {
                            None
                        };
                        let (logout_eng, logout_ns) = match &temp {
                            Some((e, _)) => (e, None),
                            None => (&engine, ns.as_ref()),
                        };
                        let logout_res = tokio::select! {
                            biased;
                            () = cancel.cancelled() => None,
                            res = logout_eng.logout(logout_ns) => Some(res),
                        };
                        if let Some((temp_eng, temp_backend)) = temp {
                            temp_eng.persist_resolved_peers().await;
                            temp_backend.shutdown().await;
                        }
                        let Some(logout_res) = logout_res else { break };
                        match logout_res {
                            Ok(summary) => {
                                if target_is_active {
                                    match build_engine_for_namespace(
                                        engine.config(),
                                        &base_app_profile,
                                        configured_ntp.as_deref(),
                                        &storage,
                                        engine.secrets(),
                                        &active_ns,
                                        &cancel,
                                    )
                                    .await
                                    {
                                        Ok((new_eng, new_backend)) => {
                                            swap_engine_backend(
                                                &mut managed_backend,
                                                &mut engine,
                                                &mut event_rx,
                                                new_eng,
                                                new_backend,
                                            )
                                            .await;
                                        }
                                        Err(_) if cancel.is_cancelled() => break,
                                        Err(_) => {}
                                    }
                                }
                                let _ = update_tx.send(WorkerUpdate::LoggedOut(summary)).await;
                                let eng = Arc::clone(&engine);
                                let st = storage.clone();
                                let active_clone = active_ns.clone();
                                let limit = config.history_limit;
                                let tx = update_tx.clone();
                                bg_tasks.spawn(async move {
                                    refresh_accounts(&eng, &st, &tx).await;
                                    if target_is_active {
                                        refresh_tasks_and_history(
                                            &eng,
                                            &st,
                                            &active_clone,
                                            limit,
                                            &tx,
                                        )
                                        .await;
                                    }
                                });
                            }
                            Err(err) => {
                                let _ = update_tx
                                    .send(WorkerUpdate::StatusBanner {
                                        is_error: true,
                                        message: format!("Logout failed: {err}"),
                                    })
                                    .await;
                            }
                        }
                    }
                }
            }
            Some(_) = bg_tasks.join_next(), if !bg_tasks.is_empty() => {}
        }
    }

    quiesce_worker_tasks(&mut bg_tasks, &engine, &storage).await;
    if let Some(sb) = managed_backend {
        sb.shutdown().await;
    }
}

enum TaskControlAction {
    Pause,
    Cancel,
}

/// Bounded wait for in-flight tasks to wind down after cancellation before
/// remaining tasks are aborted during namespace switch, logout, or shutdown.
const QUIESCE_DRAIN: Duration = Duration::from_secs(2);

fn login_error_message(err: &tdl_engine::EngineError) -> String {
    match err {
        tdl_engine::EngineError::AuthError(inner) => format!("Login failed: {inner}"),
        other => format!("Login failed: {other}"),
    }
}

async fn quiesce_worker_tasks(
    bg_tasks: &mut JoinSet<()>,
    engine: &EngineHandle,
    storage: &StorageHandle,
) {
    engine.persist_resolved_peers().await;
    engine.cancel_all().await;
    let _ = tokio::time::timeout(QUIESCE_DRAIN, async {
        while bg_tasks.join_next().await.is_some() {}
    })
    .await;
    bg_tasks.shutdown().await;
    let _ = storage.flush().await;
}

async fn swap_engine_backend(
    managed_backend: &mut Option<Arc<GrammersBackend>>,
    engine: &mut Arc<EngineHandle>,
    event_rx: &mut broadcast::Receiver<EngineEvent>,
    new_eng: Arc<EngineHandle>,
    new_backend: Arc<GrammersBackend>,
) {
    if let Some(prev_backend) = managed_backend.replace(new_backend) {
        prev_backend.shutdown().await;
    }
    *engine = new_eng;
    *event_rx = engine.subscribe();
}

fn spawn_tasks_refresh(
    bg_tasks: &mut JoinSet<()>,
    engine: &Arc<EngineHandle>,
    storage: &StorageHandle,
    ns: &tdl_core::Namespace,
    limit: usize,
    update_tx: &mpsc::Sender<WorkerUpdate>,
) {
    let eng = Arc::clone(engine);
    let st = storage.clone();
    let ns = ns.clone();
    let tx = update_tx.clone();
    bg_tasks.spawn(async move {
        refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
    });
}

fn spawn_namespace_refresh(
    bg_tasks: &mut JoinSet<()>,
    engine: &Arc<EngineHandle>,
    storage: &StorageHandle,
    ns: &tdl_core::Namespace,
    limit: usize,
    update_tx: &mpsc::Sender<WorkerUpdate>,
) {
    let eng = Arc::clone(engine);
    let st = storage.clone();
    let ns = ns.clone();
    let tx = update_tx.clone();
    bg_tasks.spawn(async move {
        refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
        refresh_network_metrics(&eng, &ns, &tx).await;
        let snap = eng.snapshot().await;
        let _ = tx.send(WorkerUpdate::EngineSnapshot(Box::new(snap))).await;
        refresh_accounts(&eng, &st, &tx).await;
        load_dialogs(&eng, &ns, &tx).await;
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_task_control(
    bg_tasks: &mut JoinSet<()>,
    engine: &Arc<EngineHandle>,
    storage: &StorageHandle,
    ns: &tdl_core::Namespace,
    limit: usize,
    update_tx: &mpsc::Sender<WorkerUpdate>,
    id: tdl_core::TransferId,
    action: TaskControlAction,
) {
    let eng = Arc::clone(engine);
    let st = storage.clone();
    let ns = ns.clone();
    let tx = update_tx.clone();
    bg_tasks.spawn(async move {
        let name = match st.get_task(id).await {
            Ok(Some(task)) => task_name(&task),
            _ => id.to_string(),
        };
        let (res, ok_verb, err_verb) = match action {
            TaskControlAction::Pause => (eng.pause_task(id).await, "Paused", "Pause"),
            TaskControlAction::Cancel => (eng.cancel_task(id).await, "Canceled", "Cancel"),
        };
        let (is_error, message) = match res {
            Ok(()) => (false, format!("{ok_verb} '{name}'")),
            Err(err) => (true, format!("{err_verb} '{name}' failed: {err}")),
        };
        let _ = tx
            .send(WorkerUpdate::StatusBanner { is_error, message })
            .await;
        refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_qr_step(
    bg_tasks: &mut JoinSet<()>,
    engine: &Arc<EngineHandle>,
    storage: &StorageHandle,
    ns: &tdl_core::Namespace,
    update_tx: &mpsc::Sender<WorkerUpdate>,
    is_start: bool,
    qr_poll_in_flight: &Arc<AtomicBool>,
) {
    let poll_guard = if is_start {
        None
    } else {
        match qr_poll_in_flight.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => Some(Arc::clone(qr_poll_in_flight)),
            Err(_) => return,
        }
    };
    let eng = Arc::clone(engine);
    let st = storage.clone();
    let ns = ns.clone();
    let tx = update_tx.clone();
    bg_tasks.spawn(async move {
        let _poll_guard = poll_guard.map(scopeguard);
        let res = if is_start {
            eng.login_qr_start(&[]).await
        } else {
            eng.login_qr_step(&[]).await
        };
        match res {
            Ok(step) => {
                let succeeded = matches!(step, tdl_engine::QrStepOutcome::Success(_));
                let _ = tx
                    .send(WorkerUpdate::AuthQrStep {
                        namespace: ns.clone(),
                        step,
                    })
                    .await;
                refresh_accounts(&eng, &st, &tx).await;
                if succeeded {
                    load_dialogs(&eng, &ns, &tx).await;
                }
            }
            Err(err) => {
                let label = if is_start {
                    "QR login start failed"
                } else {
                    "QR login step failed"
                };
                let _ = tx
                    .send(WorkerUpdate::StatusBanner {
                        is_error: true,
                        message: format!("{label}: {err}"),
                    })
                    .await;
            }
        }
    });
}
