use std::path::{Path, PathBuf};
use std::sync::Arc;

use tdl_core::{
    AppProfile, DESKTOP_APP_HASH, DESKTOP_APP_ID, MediaDescriptor, Namespace, OriginRef,
    TransferKind, TransferState, sanitize_filename_component,
};
use tdl_engine::{
    CancelToken, EngineConfig, EngineEvent, EngineHandle, ForwardMode, ForwardOptions,
    KernelDownloadRequest, TdataAccountSelector, TdataImportOptions, UploadOptions, inspect_tdata,
};
use tdl_protocol::{
    GrammersBackend, HistoryQuery, LinkTarget, MediaPool, MtprotoBackend, ParsedLink, TdlSession,
};
use tdl_storage::{SecretStore, StorageHandle};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinSet;

use crate::config::{TuiConfig, TuiView};
use crate::state::{UiCommand, WorkerUpdate, message_media_name};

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
                        bg_tasks.spawn(async move {
                            if let Err(err) = eng.resume_task(id).await {
                                let _ = tx.send(WorkerUpdate::StatusBanner {
                                    is_error: true,
                                    message: format!("Resume failed: {err}"),
                                }).await;
                                return;
                            }
                            refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;

                            match st.get_task(id).await {
                                Ok(Some(task)) if task.kind == TransferKind::Download => {
                                    if let (Some(media), Some(dest)) = (task.media, task.destination)
                                    {
                                        let base_dir = dest
                                            .parent()
                                            .filter(|p| !p.as_os_str().is_empty())
                                            .unwrap_or_else(|| Path::new("."))
                                            .to_path_buf();
                                        let rel = dest
                                            .file_name()
                                            .map(PathBuf::from)
                                            .unwrap_or_else(|| PathBuf::from("download.bin"));
                                        let _ = tx
                                            .send(WorkerUpdate::StatusBanner {
                                                is_error: false,
                                                message: format!("Resumed download {id}"),
                                            })
                                            .await;
                                        if let Err(err) = eng
                                            .run_download(
                                                KernelDownloadRequest {
                                                    task_id: Some(task.id),
                                                    namespace: task.namespace,
                                                    media,
                                                    base_dir,
                                                    relative_path: rel,
                                                    create_base_dir: true,
                                                    overwrite: false,
                                                    restart: false,
                                                    pause_on_cancel: true,
                                                    takeout: None,
                                                },
                                                dl_cancel,
                                            )
                                            .await
                                        {
                                            let _ = tx
                                                .send(WorkerUpdate::StatusBanner {
                                                    is_error: true,
                                                    message: format!("Download stopped ({id}): {err}"),
                                                })
                                                .await;
                                        }
                                        refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
                                    } else {
                                        let _ = tx
                                            .send(WorkerUpdate::StatusBanner {
                                                is_error: false,
                                                message: format!("Task {id} queued"),
                                            })
                                            .await;
                                    }
                                }
                                Ok(Some(task)) if task.kind == TransferKind::Upload => {
                                    if let Some(src_path) = task.destination {
                                        let _ = tx
                                            .send(WorkerUpdate::StatusBanner {
                                                is_error: false,
                                                message: format!("Resumed upload {id}"),
                                            })
                                            .await;
                                        match eng
                                            .submit_upload(
                                                UploadOptions {
                                                    namespace: task.namespace.clone(),
                                                    paths: vec![src_path],
                                                    include_exts: Vec::new(),
                                                    exclude_exts: Vec::new(),
                                                    chat: None,
                                                    topic_id: None,
                                                    caption: None,
                                                    photo: false,
                                                    group: false,
                                                    remove: false,
                                                    restart: false,
                                                },
                                                dl_cancel,
                                            )
                                            .await
                                        {
                                            Ok(_) => {
                                                mark_task_completed_if_still_queued(&st, task.id)
                                                    .await;
                                            }
                                            Err(err) => {
                                                let _ = tx
                                                    .send(WorkerUpdate::StatusBanner {
                                                        is_error: true,
                                                        message: format!(
                                                            "Upload stopped ({id}): {err}"
                                                        ),
                                                    })
                                                    .await;
                                            }
                                        }
                                        refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
                                    } else {
                                        let _ = tx
                                            .send(WorkerUpdate::StatusBanner {
                                                is_error: false,
                                                message: format!("Upload task {id} queued"),
                                            })
                                            .await;
                                    }
                                }
                                Ok(Some(task)) if task.kind == TransferKind::Forward => {
                                    if let Some(from_url) = forward_resume_url(&task) {
                                        let _ = tx
                                            .send(WorkerUpdate::StatusBanner {
                                                is_error: false,
                                                message: format!("Resumed forward {id}"),
                                            })
                                            .await;
                                        match eng
                                            .submit_forward(
                                                ForwardOptions {
                                                    namespace: task.namespace.clone(),
                                                    from: vec![from_url],
                                                    to: None,
                                                    topic_id: None,
                                                    edit: None,
                                                    mode: ForwardMode::Direct,
                                                    silent: false,
                                                    dry_run: false,
                                                    single: true,
                                                    desc: false,
                                                    drop_author: false,
                                                    drop_captions: false,
                                                },
                                                dl_cancel,
                                            )
                                            .await
                                        {
                                            Ok(_) => {
                                                mark_task_completed_if_still_queued(&st, task.id)
                                                    .await;
                                            }
                                            Err(err) => {
                                                let _ = tx
                                                    .send(WorkerUpdate::StatusBanner {
                                                        is_error: true,
                                                        message: format!(
                                                            "Forward stopped ({id}): {err}"
                                                        ),
                                                    })
                                                    .await;
                                            }
                                        }
                                        refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
                                    } else {
                                        let _ = tx
                                            .send(WorkerUpdate::StatusBanner {
                                                is_error: false,
                                                message: format!("Forward task {id} queued"),
                                            })
                                            .await;
                                    }
                                }
                                Ok(_) => {
                                    let _ = tx
                                        .send(WorkerUpdate::StatusBanner {
                                            is_error: false,
                                            message: format!("Task {id} queued"),
                                        })
                                        .await;
                                }
                                Err(err) => {
                                    let _ = tx
                                        .send(WorkerUpdate::StatusBanner {
                                            is_error: true,
                                            message: format!("Failed to load task {id}: {err}"),
                                        })
                                        .await;
                                }
                            }
                        });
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
                        bg_tasks.spawn(async move {
                            let raw_name = message_media_name(&message);
                            let rel_name = sanitize_filename_component(&raw_name, 255)
                                .ok()
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| format!("msg_{}.bin", message.id));
                            let media = match MediaDescriptor::try_from(*message) {
                                Ok(m) => m,
                                Err(err) => {
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: true,
                                        message: format!("Cannot download item: {err}"),
                                    }).await;
                                    return;
                                }
                            };
                            let _ = tx.send(WorkerUpdate::StatusBanner {
                                is_error: false,
                                message: format!("Starting download '{rel_name}' from {peer_title}"),
                            }).await;
                            match eng
                                .run_download(
                                    KernelDownloadRequest {
                                        task_id: None,
                                        namespace: ns.clone(),
                                        media,
                                        base_dir: dl_dir,
                                        relative_path: PathBuf::from(&rel_name),
                                        create_base_dir: true,
                                        overwrite: false,
                                        restart: false,
                                        pause_on_cancel: true,
                                        takeout: None,
                                    },
                                    dl_cancel,
                                )
                                .await
                            {
                                Ok(res) => {
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: false,
                                        message: format!(
                                            "Downloaded '{}' ({} bytes)",
                                            res.destination.display(),
                                            res.total_bytes
                                        ),
                                    }).await;
                                }
                                Err(err) => {
                                    let _ = tx.send(WorkerUpdate::StatusBanner {
                                        is_error: true,
                                        message: format!("Download '{rel_name}' failed: {err}"),
                                    }).await;
                                }
                            }
                            refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
                        });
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
                                if target_is_active
                                    && let Ok((new_eng, new_backend)) = build_engine_for_namespace(
                                        engine.config(),
                                        &base_app_profile,
                                        configured_ntp.as_deref(),
                                        &storage,
                                        engine.secrets(),
                                        &active_ns,
                                    )
                                    .await
                                {
                                    if let Some(prev_backend) = managed_backend.replace(new_backend)
                                    {
                                        prev_backend.shutdown().await;
                                    }
                                    engine = new_eng;
                                    event_rx = engine.subscribe();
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
    if let Some(sb) = managed_backend {
        engine.cancel_all().await;
        let _ = storage.flush().await;
        sb.shutdown().await;
    }
}

async fn build_engine_for_namespace(
    template_cfg: &EngineConfig,
    base_app_profile: &AppProfile,
    configured_ntp: Option<&str>,
    storage: &StorageHandle,
    secrets: &SecretStore,
    ns: &Namespace,
) -> Result<(Arc<EngineHandle>, Arc<GrammersBackend>), String> {
    let loaded = storage
        .load_session_rehydrated(secrets, ns)
        .await
        .map_err(|e| e.to_string())?;

    let mut cfg = template_cfg.clone();
    cfg.app.namespace = ns.clone();
    cfg.app.app_profile = base_app_profile.clone();
    cfg.app.ntp_server = configured_ntp.map(str::to_owned);

    let session = match loaded {
        Some((snapshot, creds)) => {
            if matches!(cfg.app.app_profile, AppProfile::Builtin { .. })
                && creds.app_id > 0
                && !creds.app_hash.trim().is_empty()
            {
                if creds.app_id == DESKTOP_APP_ID && creds.app_hash.as_str() == DESKTOP_APP_HASH {
                    cfg.app.app_profile = AppProfile::desktop();
                } else if let Ok(profile) =
                    AppProfile::custom(creds.app_id, creds.app_hash.as_str())
                {
                    cfg.app.app_profile = profile;
                }
            }
            Arc::new(TdlSession::from_snapshot(snapshot))
        }
        None => {
            if let Some(addr) = cfg.app.mtproto_endpoint {
                let s = TdlSession::new(1);
                s.set_dc_endpoint(1, addr, None, false, false);
                Arc::new(s)
            } else {
                Arc::new(TdlSession::default())
            }
        }
    };

    let backend_cfg = cfg.to_backend_config();
    let backend = Arc::new(
        GrammersBackend::connect(session, backend_cfg)
            .await
            .map_err(|e| e.to_string())?,
    );
    let open_res = EngineHandle::open(
        cfg.clone(),
        storage.clone(),
        secrets.clone(),
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn MediaPool>,
    )
    .await;
    let new_engine = match open_res {
        Ok(eng) => Arc::new(eng),
        Err(_) if cfg.app.ntp_server.is_some() => {
            let mut fallback_cfg = cfg;
            fallback_cfg.app.ntp_server = None;
            match EngineHandle::open(
                fallback_cfg,
                storage.clone(),
                secrets.clone(),
                Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
                Arc::clone(&backend) as Arc<dyn MediaPool>,
            )
            .await
            {
                Ok(eng) => Arc::new(eng),
                Err(err) => {
                    backend.shutdown().await;
                    return Err(err.to_string());
                }
            }
        }
        Err(err) => {
            backend.shutdown().await;
            return Err(err.to_string());
        }
    };
    Ok((new_engine, backend))
}

async fn mark_task_completed_if_still_queued(storage: &StorageHandle, id: tdl_core::TransferId) {
    if let Ok(Some(cur)) = storage.get_task(id).await
        && cur.state == TransferState::Queued
    {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(cur.updated_at_ms, |d| {
                i64::try_from(d.as_millis()).unwrap_or(cur.updated_at_ms)
            });
        let _ = storage
            .update_task_state(id, TransferState::Completed, None, None, now_ms)
            .await;
    }
}

fn forward_resume_url(task: &tdl_core::TransferTask) -> Option<String> {
    if let Some(ParsedLink {
        ref target,
        message_id,
        ..
    }) = task.source_link
    {
        return Some(match target {
            LinkTarget::Username(u) => format!("https://t.me/{u}/{message_id}"),
            LinkTarget::ChannelId(c) | LinkTarget::NumericId(c) => {
                format!("https://t.me/c/{c}/{message_id}")
            }
        });
    }
    if let Some(ref media) = task.media
        && let OriginRef::Message {
            ref peer,
            message_id,
        } = media.origin
    {
        return Some(format!("https://t.me/c/{}/{message_id}", peer.id.abs()));
    }
    None
}

async fn refresh_tasks_and_history(
    engine: &EngineHandle,
    storage: &StorageHandle,
    ns: &Namespace,
    history_limit: usize,
    tx: &mpsc::Sender<WorkerUpdate>,
) {
    match storage.list_tasks(Some(ns), None).await {
        Ok(tasks) => {
            let _ = tx
                .send(WorkerUpdate::TasksLoaded {
                    namespace: ns.clone(),
                    tasks,
                })
                .await;
        }
        Err(err) => {
            let _ = tx
                .send(WorkerUpdate::StatusBanner {
                    is_error: true,
                    message: format!("Failed to list tasks: {err}"),
                })
                .await;
        }
    }

    match storage.query_history(ns, history_limit).await {
        Ok(history) => {
            let _ = tx
                .send(WorkerUpdate::HistoryLoaded {
                    namespace: ns.clone(),
                    history,
                })
                .await;
        }
        Err(err) => {
            let _ = tx
                .send(WorkerUpdate::StatusBanner {
                    is_error: true,
                    message: format!("Failed to query history: {err}"),
                })
                .await;
        }
    }

    let _ = engine.pool_metrics().await;
}

async fn load_dialogs(engine: &EngineHandle, ns: &Namespace, tx: &mpsc::Sender<WorkerUpdate>) {
    match engine.backend().list_dialogs().await {
        Ok(dialogs) => {
            let _ = tx
                .send(WorkerUpdate::DialogsLoaded {
                    namespace: ns.clone(),
                    dialogs,
                    error: None,
                })
                .await;
        }
        Err(err) => {
            let _ = tx
                .send(WorkerUpdate::DialogsLoaded {
                    namespace: ns.clone(),
                    dialogs: Vec::new(),
                    error: Some(err.to_string()),
                })
                .await;
        }
    }
}

async fn refresh_network_metrics(
    engine: &EngineHandle,
    ns: &Namespace,
    tx: &mpsc::Sender<WorkerUpdate>,
) {
    let pool = engine.pool_metrics().await;
    let ntp_offset_ms = engine.ntp_offset_ms();
    let _ = tx
        .send(WorkerUpdate::NetworkMetricsLoaded {
            namespace: ns.clone(),
            pool,
            ntp_offset_ms,
        })
        .await;
}

async fn refresh_network(
    engine: &EngineHandle,
    ns: &Namespace,
    ntp_probe: Option<&str>,
    tx: &mpsc::Sender<WorkerUpdate>,
) {
    let pool = engine.pool_metrics().await;
    let ntp_offset_ms = engine.ntp_offset_ms();
    let effective_probe = ntp_probe.or(engine.config().app.ntp_server.as_deref());
    match engine.doctor_diagnostics(effective_probe).await {
        Ok(mut report) => {
            if report.config.ntp_server.is_none()
                && let Some(server) = ntp_probe
            {
                report.config.ntp_server = Some(server.to_string());
                report.ntp.configured_server = Some(server.to_string());
            }
            let _ = tx
                .send(WorkerUpdate::NetworkDiagnosticsLoaded {
                    namespace: ns.clone(),
                    pool,
                    ntp_offset_ms,
                    doctor: Some(Box::new(report)),
                    error: None,
                })
                .await;
        }
        Err(err) => {
            let _ = tx
                .send(WorkerUpdate::NetworkDiagnosticsLoaded {
                    namespace: ns.clone(),
                    pool,
                    ntp_offset_ms,
                    doctor: None,
                    error: Some(err.to_string()),
                })
                .await;
        }
    }
}

async fn refresh_accounts(
    engine: &EngineHandle,
    storage: &StorageHandle,
    tx: &mpsc::Sender<WorkerUpdate>,
) {
    let accounts_res = engine.list_accounts().await;
    let namespaces_res = storage.list_namespaces().await;
    match (accounts_res, namespaces_res) {
        (Ok(accounts), Ok(namespaces)) => {
            let _ = tx
                .send(WorkerUpdate::AccountsLoaded {
                    accounts,
                    namespaces,
                    error: None,
                })
                .await;
        }
        (Ok(accounts), Err(err)) => {
            let _ = tx
                .send(WorkerUpdate::AccountsLoaded {
                    accounts,
                    namespaces: Vec::new(),
                    error: Some(err.to_string()),
                })
                .await;
        }
        (Err(err), Ok(namespaces)) => {
            let _ = tx
                .send(WorkerUpdate::AccountsLoaded {
                    accounts: Vec::new(),
                    namespaces,
                    error: Some(err.to_string()),
                })
                .await;
        }
        (Err(err1), Err(err2)) => {
            let _ = tx
                .send(WorkerUpdate::AccountsLoaded {
                    accounts: Vec::new(),
                    namespaces: Vec::new(),
                    error: Some(format!("{err1}; {err2}")),
                })
                .await;
        }
    }
}
