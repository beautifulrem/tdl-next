//! Long-running per-task worker command handlers (resume and media download).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tdl_core::{MediaDescriptor, Namespace, TransferId, TransferKind, sanitize_filename_component};
use tdl_engine::{
    CancelToken, EngineHandle, ForwardMode, ForwardOptions, KernelDownloadRequest, UploadOptions,
};
use tdl_protocol::MessageSummary;
use tdl_storage::StorageHandle;
use tokio::sync::mpsc;

use super::queries::{
    forward_resume_url, mark_task_completed_if_still_queued, refresh_tasks_and_history,
};
use crate::state::{WorkerUpdate, message_media_name};

/// Resumes a persisted `Paused`/`Failed` task and re-dispatches its transfer kind.
pub(super) async fn resume_task(
    eng: Arc<EngineHandle>,
    st: StorageHandle,
    ns: Namespace,
    tx: mpsc::Sender<WorkerUpdate>,
    limit: usize,
    dl_cancel: CancelToken,
    id: TransferId,
) {
    if let Ok(Some(task)) = st.get_task(id).await
        && matches!(task.kind, TransferKind::Upload | TransferKind::Forward)
    {
        let cmd = if task.kind == TransferKind::Upload {
            "up"
        } else {
            "fwd"
        };
        let _ = tx
                .send(WorkerUpdate::StatusBanner {
                    is_error: true,
                    message: format!(
                        "Resuming uploads/forwards from the TUI isn't supported (target chat is not stored); re-run the original `tdln {cmd}` command"
                    ),
                })
                .await;
        return;
    }
    if let Err(err) = eng.resume_task(id).await {
        let _ = tx
            .send(WorkerUpdate::StatusBanner {
                is_error: true,
                message: format!("Resume failed: {err}"),
            })
            .await;
        return;
    }
    refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;

    match st.get_task(id).await {
        Ok(Some(task)) if task.kind == TransferKind::Download => {
            if let (Some(media), Some(dest)) = (task.media, task.destination) {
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
                        mark_task_completed_if_still_queued(&st, task.id).await;
                    }
                    Err(err) => {
                        let _ = tx
                            .send(WorkerUpdate::StatusBanner {
                                is_error: true,
                                message: format!("Upload stopped ({id}): {err}"),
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
                        mark_task_completed_if_still_queued(&st, task.id).await;
                    }
                    Err(err) => {
                        let _ = tx
                            .send(WorkerUpdate::StatusBanner {
                                is_error: true,
                                message: format!("Forward stopped ({id}): {err}"),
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
}

/// Downloads a single chat media `message` into `dl_dir` under the active namespace.
#[allow(clippy::too_many_arguments)]
pub(super) async fn start_media_download(
    eng: Arc<EngineHandle>,
    st: StorageHandle,
    ns: Namespace,
    tx: mpsc::Sender<WorkerUpdate>,
    limit: usize,
    dl_dir: PathBuf,
    dl_cancel: CancelToken,
    peer_title: String,
    message: Box<MessageSummary>,
) {
    let raw_name = message_media_name(&message);
    let rel_name = sanitize_filename_component(&raw_name, 255)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("msg_{}.bin", message.id));
    let media = match MediaDescriptor::try_from(*message) {
        Ok(m) => m,
        Err(err) => {
            let _ = tx
                .send(WorkerUpdate::StatusBanner {
                    is_error: true,
                    message: format!("Cannot download item: {err}"),
                })
                .await;
            return;
        }
    };
    let _ = tx
        .send(WorkerUpdate::StatusBanner {
            is_error: false,
            message: format!("Starting download '{rel_name}' from {peer_title}"),
        })
        .await;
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
            let _ = tx
                .send(WorkerUpdate::StatusBanner {
                    is_error: false,
                    message: format!(
                        "Downloaded '{}' ({} bytes)",
                        res.destination.display(),
                        res.total_bytes
                    ),
                })
                .await;
        }
        Err(err) => {
            let _ = tx
                .send(WorkerUpdate::StatusBanner {
                    is_error: true,
                    message: format!("Download '{rel_name}' failed: {err}"),
                })
                .await;
        }
    }
    refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
}
