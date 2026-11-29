mod commands;
mod queries;
mod rebind;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use tdl_engine::{
    CancelToken, EngineEvent, EngineHandle, TdataAccountSelector, TdataImportOptions, inspect_tdata,
};
use tdl_protocol::{GrammersBackend, HistoryQuery};
use tdl_storage::StorageHandle;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinSet;

use crate::config::{TuiConfig, TuiView};
use crate::state::{UiCommand, WorkerUpdate};
use queries::{
    load_dialogs, refresh_accounts, refresh_network, refresh_network_metrics,
    refresh_tasks_and_history, spawn_coalesced_tasks_refresh,
};
use rebind::build_engine_for_namespace;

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
                            let eng = Arc::clone(&engine);
                            let st = storage.clone();
                            let ns = active_ns.clone();
                            let tx = update_tx.clone();
                            let limit = config.history_limit;
                            bg_tasks.spawn(async move {
                                refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
                            });
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let snap = engine.snapshot().await;
                        if update_tx.send(WorkerUpdate::EngineSnapshot(Box::new(snap))).await.is_err() {
                            break;
                        }
                        let eng = Arc::clone(&engine);
                        let st = storage.clone();
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        let limit = config.history_limit;
                        bg_tasks.spawn(async move {
                            refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
                        });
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
                                bg_tasks.abort_all();
                                while bg_tasks.join_next().await.is_some() {}
                                engine.cancel_all().await;
                                let _ = storage.flush().await;
                                if let Some(prev_backend) = managed_backend.replace(new_backend) {
                                    prev_backend.shutdown().await;
                                }
                                active_ns = ns.clone();
                                engine = new_eng;
                                event_rx = engine.subscribe();

                                let eng = Arc::clone(&engine);
                                let st = storage.clone();
                                let tx = update_tx.clone();
                                let limit = config.history_limit;
                                bg_tasks.spawn(async move {
                                    let snap = eng.snapshot().await;
                                    let _ =
                                        tx.send(WorkerUpdate::EngineSnapshot(Box::new(snap))).await;
                                    refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
                                    refresh_accounts(&eng, &st, &tx).await;
                                    load_dialogs(&eng, &ns, &tx).await;
                                });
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
                                let eng = Arc::clone(&engine);
                                let st = storage.clone();
                                let revert_ns = active_ns.clone();
                                let tx = update_tx.clone();
                                let limit = config.history_limit;
                                bg_tasks.spawn(async move {
                                    let snap = eng.snapshot().await;
                                    let _ =
                                        tx.send(WorkerUpdate::EngineSnapshot(Box::new(snap))).await;
                                    refresh_tasks_and_history(&eng, &st, &revert_ns, limit, &tx)
                                        .await;
                                    refresh_accounts(&eng, &st, &tx).await;
                                    load_dialogs(&eng, &revert_ns, &tx).await;
                                });
                            }
                        }
                    }
                    UiCommand::PauseTask(id) => {
                        let eng = Arc::clone(&engine);
                        let st = storage.clone();
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        let limit = config.history_limit;
                        bg_tasks.spawn(async move {
                            match eng.pause_task(id).await {
                                Ok(()) => {
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: false,
                                        message: format!("Paused task {id}"),
                                    }).await;
                                }
                                Err(err) => {
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: true,
                                        message: format!("Pause failed: {err}"),
                                    }).await;
                                }
                            }
                            refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
                        });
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
                        let eng = Arc::clone(&engine);
                        let st = storage.clone();
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        let limit = config.history_limit;
                        bg_tasks.spawn(async move {
                            match eng.cancel_task(id).await {
                                Ok(()) => {
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: false,
                                        message: format!("Canceled task {id}"),
                                    }).await;
                                }
                                Err(err) => {
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: true,
                                        message: format!("Cancel failed: {err}"),
                                    }).await;
                                }
                            }
                            refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
                        });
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
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: true,
                                        message: format!("Login code start failed: {err}"),
                                    }).await;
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
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: true,
                                        message: format!("Login code sign-in failed: {err}"),
                                    }).await;
                                }
                            }
                        });
                    }
                    UiCommand::LoginPassword { challenge, password } => {
                        let eng = Arc::clone(&engine);
                        let st = storage.clone();
                        let tx = update_tx.clone();
                        bg_tasks.spawn(async move {
                            match eng.login_password(&challenge, &password).await {
                                Ok(info) => {
                                    let _ = tx.send(WorkerUpdate::AuthCompleted(info)).await;
                                    refresh_accounts(&eng, &st, &tx).await;
                                }
                                Err(err) => {
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: true,
                                        message: format!("2FA password failed: {err}"),
                                    }).await;
                                }
                            }
                        });
                    }
                    UiCommand::LoginQrStart => {
                        let eng = Arc::clone(&engine);
                        let st = storage.clone();
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        bg_tasks.spawn(async move {
                            match eng.login_qr_start(&[]).await {
                                Ok(step) => {
                                    let _ = tx
                                        .send(WorkerUpdate::AuthQrStep {
                                            namespace: ns,
                                            step,
                                        })
                                        .await;
                                    refresh_accounts(&eng, &st, &tx).await;
                                }
                                Err(err) => {
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: true,
                                        message: format!("QR login start failed: {err}"),
                                    }).await;
                                }
                            }
                        });
                    }
                    UiCommand::LoginQrStep => {
                        let eng = Arc::clone(&engine);
                        let st = storage.clone();
                        let ns = active_ns.clone();
                        let tx = update_tx.clone();
                        bg_tasks.spawn(async move {
                            match eng.login_qr_step(&[]).await {
                                Ok(step) => {
                                    let _ = tx
                                        .send(WorkerUpdate::AuthQrStep {
                                            namespace: ns,
                                            step,
                                        })
                                        .await;
                                    refresh_accounts(&eng, &st, &tx).await;
                                }
                                Err(err) => {
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: true,
                                        message: format!("QR login step failed: {err}"),
                                    }).await;
                                }
                            }
                        });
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
                        let import_res = if let Some(dir) = path.as_deref()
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
                        };
                        match import_res {
                            Ok(out) => {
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
                                    bg_tasks.abort_all();
                                    while bg_tasks.join_next().await.is_some() {}
                                    engine.cancel_all().await;
                                    let _ = storage.flush().await;
                                    if let Some(prev_backend) = managed_backend.replace(new_backend)
                                    {
                                        prev_backend.shutdown().await;
                                    }
                                    engine = new_eng;
                                    event_rx = engine.subscribe();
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
                            bg_tasks.abort_all();
                            while bg_tasks.join_next().await.is_some() {}
                            engine.cancel_all().await;
                            let _ = storage.flush().await;
                        }
                        match engine.logout(ns.as_ref()).await {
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
                                            if let Some(prev_backend) =
                                                managed_backend.replace(new_backend)
                                            {
                                                prev_backend.shutdown().await;
                                            }
                                            engine = new_eng;
                                            event_rx = engine.subscribe();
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

    bg_tasks.abort_all();
    while bg_tasks.join_next().await.is_some() {}
    engine.cancel_all().await;
    let _ = storage.flush().await;
    if let Some(sb) = managed_backend {
        sb.shutdown().await;
    }
}
