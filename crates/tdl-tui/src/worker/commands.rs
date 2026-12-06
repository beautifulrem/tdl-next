//! Long-running per-task worker command handlers (resume and media download).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tdl_core::{
    MediaDescriptor, TransferId, TransferKind, TransferState, sanitize_filename_component,
};
use tdl_engine::{CancelToken, KernelDownloadRequest};
use tdl_protocol::MessageSummary;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::Ctx;
use super::queries::refresh_tasks_and_history;
use crate::state::{message_media_name, task_name};

struct TaskOpSlot {
    mutex: Arc<AsyncMutex<()>>,
    resume: Option<(u64, CancelToken)>,
}

/// Serializes per-task control actions (`pause`, `cancel`, `resume` setup) and tracks in-flight
/// resume child tokens so `pause`/`cancel` cannot be silently overridden across the gap between
/// `EngineHandle::resume_task` and `EngineHandle::run_download`.
#[derive(Default)]
pub(super) struct TaskOpGates {
    slots: StdMutex<HashMap<TransferId, TaskOpSlot>>,
    next_gen: AtomicU64,
}

impl TaskOpGates {
    pub(super) async fn lock(self: &Arc<Self>, id: TransferId) -> TaskOpGuard {
        let mutex = {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let slot = slots.entry(id).or_insert_with(|| TaskOpSlot {
                mutex: Arc::new(AsyncMutex::new(())),
                resume: None,
            });
            Arc::clone(&slot.mutex)
        };
        let permit = mutex.lock_owned().await;
        TaskOpGuard {
            gates: Arc::clone(self),
            id,
            permit: Some(permit),
        }
    }

    fn cleanup_if_idle(&self, id: TransferId) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = slots.get(&id)
            && Arc::strong_count(&slot.mutex) == 1
            && slot.resume.is_none()
        {
            slots.remove(&id);
        }
    }
}

pub(super) struct TaskOpGuard {
    gates: Arc<TaskOpGates>,
    id: TransferId,
    permit: Option<OwnedMutexGuard<()>>,
}

impl TaskOpGuard {
    /// Cancels any pending or active resume token for `self.id` before an engine pause/cancel runs.
    pub(super) fn cancel_pending_resume(&self) {
        let tok = self
            .gates
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&self.id)
            .and_then(|slot| slot.resume.take().map(|(_, tok)| tok));
        if let Some(tok) = tok {
            tok.cancel();
        }
    }

    fn try_arm_resume(&self, token: CancelToken) -> Option<ResumeSlotGuard> {
        let mut slots = self.gates.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = slots.entry(self.id).or_insert_with(|| TaskOpSlot {
            mutex: Arc::new(AsyncMutex::new(())),
            resume: None,
        });
        if slot
            .resume
            .as_ref()
            .is_some_and(|(_, tok)| !tok.is_cancelled())
        {
            return None;
        }
        let generation = self.gates.next_gen.fetch_add(1, Ordering::Relaxed);
        slot.resume = Some((generation, token));
        Some(ResumeSlotGuard {
            gates: Arc::clone(&self.gates),
            id: self.id,
            generation,
        })
    }
}

impl Drop for TaskOpGuard {
    fn drop(&mut self) {
        drop(self.permit.take());
        self.gates.cleanup_if_idle(self.id);
    }
}

struct ResumeSlotGuard {
    gates: Arc<TaskOpGates>,
    id: TransferId,
    generation: u64,
}

impl Drop for ResumeSlotGuard {
    fn drop(&mut self) {
        let mut slots = self.gates.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = slots.get_mut(&self.id) {
            if slot
                .resume
                .as_ref()
                .is_some_and(|(g, _)| *g == self.generation)
            {
                slot.resume = None;
            }
            if Arc::strong_count(&slot.mutex) == 1 && slot.resume.is_none() {
                slots.remove(&self.id);
            }
        }
    }
}

/// Resumes a persisted `Paused`/`Failed` download; uploads and forwards are refused because
/// their target chat is not stored with the task.
pub(super) async fn resume_task(c: Ctx, dl_cancel: CancelToken, id: TransferId) {
    let eng = &c.engine;
    let st = &c.storage;
    let op_guard = c.task_ops.lock(id).await;
    let item_cancel = dl_cancel.child_token();
    let Some(_resume_slot) = op_guard.try_arm_resume(item_cancel.clone()) else {
        return;
    };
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
        drop(op_guard);
        c.banner(true, message).await;
        return;
    }
    if let Err(err) = eng.resume_task(id).await {
        drop(op_guard);
        c.banner(true, format!("Resume failed: {err}")).await;
        return;
    }

    let task = match st.get_task(id).await {
        Ok(Some(task)) if task.state == TransferState::Queued => task,
        Ok(Some(_)) => return,
        Ok(None) => {
            drop(op_guard);
            c.banner(false, format!("Task {id} queued")).await;
            return;
        }
        Err(err) => {
            drop(op_guard);
            c.banner(true, format!("Failed to load task {id}: {err}"))
                .await;
            return;
        }
    };
    let name = task_name(&task);
    let (Some(media), Some(dest)) = (task.media, task.destination) else {
        drop(op_guard);
        c.banner(false, format!("Queued '{name}'")).await;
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
    c.banner(false, format!("Resumed '{name}'")).await;
    drop(op_guard);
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
            item_cancel.clone(),
        )
        .await
        && !err.is_canceled()
        && !item_cancel.is_cancelled()
    {
        c.banner(true, format!("Download '{name}' failed: {err}"))
            .await;
    }
    refresh_tasks_and_history(&c).await;
}

/// Downloads a single chat media `message` into `dl_dir` under the active namespace.
pub(super) async fn start_media_download(
    c: Ctx,
    dl_dir: PathBuf,
    dl_cancel: CancelToken,
    peer_title: String,
    message: Box<MessageSummary>,
) {
    let eng = &c.engine;
    let ns = &c.ns;
    let raw_name = message_media_name(&message);
    let rel_name = sanitize_filename_component(&raw_name, 255)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("msg_{}.bin", message.id));
    let media = match MediaDescriptor::try_from(*message) {
        Ok(m) => m,
        Err(err) => {
            c.banner(true, format!("Cannot download item: {err}")).await;
            return;
        }
    };
    c.banner(
        false,
        format!("Starting download '{rel_name}' from {peer_title}"),
    )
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
            let message = format!(
                "Downloaded '{}' ({} bytes)",
                res.destination.display(),
                res.total_bytes
            );
            c.banner(false, message).await;
        }
        // Pause/cancel report their own banner; don't overwrite it with the cancellation error.
        Err(err) if err.is_canceled() => {}
        Err(err) => {
            c.banner(true, format!("Download '{rel_name}' failed: {err}"))
                .await;
        }
    }
    refresh_tasks_and_history(&c).await;
}
