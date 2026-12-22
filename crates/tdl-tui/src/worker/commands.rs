//! Long-running per-task worker command handlers (resume and media download).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tdl_core::{
    MediaDescriptor, TransferId, TransferKind, TransferState, sanitize_filename_component,
};
use tdl_engine::{CancelToken, EngineError, KernelDownloadRequest, KernelDownloadResult};
use tdl_protocol::MessageSummary;
use tokio::sync::oneshot;

use super::Ctx;
use super::queries::refresh_tasks_and_history;
use crate::state::{message_media_name, task_name};

struct TaskOpSlot {
    locked: bool,
    queue: VecDeque<oneshot::Sender<()>>,
    resume: Option<(u64, CancelToken)>,
}

/// Strictly FIFO per-task serialization gate for control commands (`pause`, `cancel`, `resume`
/// setup). Tickets are enqueued synchronously in `Worker::on_command` before spawning so rapid
/// back-to-back commands for the same task never invert under Tokio task scheduling.
#[derive(Default)]
pub(super) struct TaskOpGates {
    slots: StdMutex<HashMap<TransferId, TaskOpSlot>>,
    next_gen: AtomicU64,
}

impl TaskOpGates {
    pub(super) fn enqueue(self: &Arc<Self>, id: TransferId) -> TaskOpTicket {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = slots.entry(id).or_insert_with(|| TaskOpSlot {
            locked: false,
            queue: VecDeque::new(),
            resume: None,
        });
        if !slot.locked {
            slot.locked = true;
            TaskOpTicket {
                gates: Arc::clone(self),
                id,
                wait_rx: None,
                acquired: true,
            }
        } else {
            let (tx, rx) = oneshot::channel();
            slot.queue.push_back(tx);
            TaskOpTicket {
                gates: Arc::clone(self),
                id,
                wait_rx: Some(rx),
                acquired: false,
            }
        }
    }

    fn release(&self, id: TransferId) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = slots.get_mut(&id) {
            while let Some(tx) = slot.queue.pop_front() {
                if tx.send(()).is_ok() {
                    return;
                }
            }
            slot.locked = false;
            if slot.resume.is_none() {
                slots.remove(&id);
            }
        }
    }
}

pub(super) struct TaskOpTicket {
    gates: Arc<TaskOpGates>,
    id: TransferId,
    wait_rx: Option<oneshot::Receiver<()>>,
    acquired: bool,
}

impl TaskOpTicket {
    pub(super) async fn acquire(mut self) -> TaskOpGuard {
        if let Some(rx) = self.wait_rx.as_mut() {
            let _ = rx.await;
            self.wait_rx = None;
            self.acquired = true;
        }
        self.acquired = false;
        TaskOpGuard {
            gates: Arc::clone(&self.gates),
            id: self.id,
        }
    }
}

impl Drop for TaskOpTicket {
    fn drop(&mut self) {
        if self.acquired {
            self.gates.release(self.id);
            return;
        }
        if let Some(mut rx) = self.wait_rx.take() {
            // Atomically reject any future `tx.send(())`; if one already landed, we own the lock.
            rx.close();
            if rx.try_recv().is_ok() {
                self.gates.release(self.id);
                return;
            }
            drop(rx);
            let mut slots = self.gates.slots.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = slots.get_mut(&self.id) {
                slot.queue.retain(|tx| !tx.is_closed());
                if !slot.locked && slot.queue.is_empty() && slot.resume.is_none() {
                    slots.remove(&self.id);
                }
            }
        }
    }
}

pub(super) struct TaskOpGuard {
    gates: Arc<TaskOpGates>,
    id: TransferId,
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
            locked: true,
            queue: VecDeque::new(),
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
        self.gates.release(self.id);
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
            if !slot.locked && slot.queue.is_empty() && slot.resume.is_none() {
                slots.remove(&self.id);
            }
        }
    }
}

async fn resume_request(
    c: &Ctx,
    id: TransferId,
) -> Result<Option<(String, KernelDownloadRequest)>, String> {
    let task = c
        .engine
        .get_task(id)
        .await
        .map_err(|err| format!("Failed to load task {id}: {err}"))?
        .ok_or_else(|| format!("Task {id} not found"))?;
    if task.kind != TransferKind::Download {
        let cmd = if task.kind == TransferKind::Upload {
            "up"
        } else {
            "fwd"
        };
        return Err(format!(
            "Resuming uploads/forwards from the TUI isn't supported (target chat is not stored); re-run the original `tdln {cmd}` command"
        ));
    }
    // The download path claims Paused/Failed/Queued tasks itself; setting Queued eagerly would
    // strand the task if validation fails before the claim.
    if !matches!(
        task.state,
        TransferState::Paused | TransferState::Failed | TransferState::Queued
    ) {
        return Ok(None);
    }
    let name = task_name(&task);
    let (Some(media), Some(dest)) = (task.media, task.destination) else {
        return Err(format!(
            "Cannot resume '{name}': missing media or destination"
        ));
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
    Ok(Some((
        name,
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
    )))
}

pub(super) async fn report_download(
    c: &Ctx,
    name: &str,
    result: Result<KernelDownloadResult, EngineError>,
) {
    let pending = |path: &Path| {
        format!(
            "File saved, sync pending. Resume to verify '{}'",
            path.display()
        )
    };
    let (is_error, message) = match result {
        Ok(file) if file.sync_error.is_some() => (true, pending(&file.destination)),
        Ok(file) if file.file_only_sync => (
            true,
            format!(
                "File verified and synced, directory sync failed: '{}'",
                file.destination.display()
            ),
        ),
        Ok(file) => {
            let path = file.destination.display();
            (
                false,
                format!("Downloaded '{path}' ({} bytes)", file.total_bytes),
            )
        }
        Err(EngineError::PartialDownload { summary, source }) if !summary.completed.is_empty() => {
            let file = &summary.completed[0];
            let saved = if file.sync_error.is_some() {
                pending(&file.destination)
            } else {
                format!("File saved at '{}'", file.destination.display())
            };
            (true, format!("{saved} ({source})"))
        }
        // Pause and cancel already reported their own banner.
        Err(err) if err.is_canceled() => return,
        // Keep recovery instructions visible in the single-line status bar.
        Err(EngineError::InvalidInput(reason)) => (true, format!("{reason} ({name})")),
        Err(err) => (true, format!("Download '{name}' failed: {err}")),
    };
    c.banner(is_error, message).await;
}

/// Resumes a persisted `Paused`/`Failed` download; uploads and forwards are refused because
/// their target chat is not stored with the task.
pub(super) async fn resume_task(
    c: Ctx,
    ticket: TaskOpTicket,
    dl_cancel: CancelToken,
    id: TransferId,
) {
    let eng = &c.engine;
    let op_guard = ticket.acquire().await;
    if dl_cancel.is_cancelled() {
        return;
    }
    let item_cancel = dl_cancel.child_token();
    let Some(resume_slot) = op_guard.try_arm_resume(item_cancel.clone()) else {
        return;
    };
    let (name, request) = match resume_request(&c, id).await {
        Ok(Some(ready)) => ready,
        Ok(None) => return,
        Err(message) => {
            drop(resume_slot);
            drop(op_guard);
            c.banner(true, message).await;
            return;
        }
    };
    if item_cancel.is_cancelled() {
        return;
    }
    c.banner(false, format!("Resumed '{name}'")).await;
    drop(op_guard);
    let dl_res = eng.resume_download(request, item_cancel.clone()).await;
    drop(resume_slot);
    match &dl_res {
        Err(EngineError::InvalidState(tid, TransferState::Canceled)) if *tid == id => {}
        Err(err)
            if item_cancel.is_cancelled()
                && !matches!(err, EngineError::PartialDownload { .. }) => {}
        _ => report_download(&c, &name, dl_res).await,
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
    let result = eng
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
        .await;
    report_download(&c, &rel_name, result).await;
    refresh_tasks_and_history(&c).await;
}
