//! Long-running per-task worker command handlers (resume and media download).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tdl_core::{MediaDescriptor, Namespace, TransferId, TransferKind, sanitize_filename_component};
use tdl_engine::{CancelToken, EngineHandle, KernelDownloadRequest};
use tdl_protocol::MessageSummary;
use tdl_storage::StorageHandle;
use tokio::sync::mpsc;

use super::queries::refresh_tasks_and_history;
use crate::state::{WorkerUpdate, message_media_name, task_name};

/// Resumes a persisted `Paused`/`Failed` download; uploads and forwards are refused because
/// their target chat is not stored with the task.
pub(super) async fn resume_task(
    eng: Arc<EngineHandle>,
    st: StorageHandle,
    ns: Namespace,
    tx: mpsc::Sender<WorkerUpdate>,
    limit: usize,
    dl_cancel: CancelToken,
    id: TransferId,
) {
    let banner = |is_error: bool, message: String| WorkerUpdate::StatusBanner { is_error, message };
    if let Ok(Some(task)) = st.get_task(id).await
        && task.kind != TransferKind::Download
    {
        let cmd = if task.kind == TransferKind::Upload {
            "up"
        } else {
            "fwd"
        };
        let message = format!(
            "Resuming uploads/forwards from the TUI isn't supported (target chat is not stored); re-run the original `tdln {cmd}` command"
        );
        let _ = tx.send(banner(true, message)).await;
        return;
    }
    if let Err(err) = eng.resume_task(id).await {
        let _ = tx.send(banner(true, format!("Resume failed: {err}"))).await;
        return;
    }
    refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;

    let task = match st.get_task(id).await {
        Ok(Some(task)) => task,
        Ok(None) => {
            let _ = tx.send(banner(false, format!("Task {id} queued"))).await;
            return;
        }
        Err(err) => {
            let _ = tx
                .send(banner(true, format!("Failed to load task {id}: {err}")))
                .await;
            return;
        }
    };
    let name = task_name(&task);
    let (Some(media), Some(dest)) = (task.media, task.destination) else {
        let _ = tx.send(banner(false, format!("Queued '{name}'"))).await;
        return;
    };
    let base_dir = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let rel = dest
        .file_name()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("download.bin"));
    let _ = tx.send(banner(false, format!("Resumed '{name}'"))).await;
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
        && !err.is_canceled()
    {
        let _ = tx
            .send(banner(true, format!("Download '{name}' failed: {err}")))
            .await;
    }
    refresh_tasks_and_history(&eng, &st, &ns, limit, &tx).await;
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
        // Pause/cancel report their own banner; don't overwrite it with the cancellation error.
        Err(err) if err.is_canceled() => {}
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
