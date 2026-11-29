//! Read-side refresh helpers that publish namespace-tagged `WorkerUpdate`s.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tdl_core::{Namespace, OriginRef, TransferState};
use tdl_engine::EngineHandle;
use tdl_protocol::{LinkTarget, ParsedLink};
use tdl_storage::StorageHandle;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::state::WorkerUpdate;

struct InFlightReset(Arc<AtomicBool>);

impl Drop for InFlightReset {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(super) fn spawn_coalesced_tasks_refresh(
    bg_tasks: &mut JoinSet<()>,
    in_flight: &Arc<AtomicBool>,
    engine: Arc<EngineHandle>,
    storage: StorageHandle,
    ns: Namespace,
    history_limit: usize,
    tx: mpsc::Sender<WorkerUpdate>,
) {
    if in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let flag = Arc::clone(in_flight);
    bg_tasks.spawn(async move {
        let _reset = InFlightReset(flag);
        let snap = engine.snapshot().await;
        let _ = tx.send(WorkerUpdate::EngineSnapshot(Box::new(snap))).await;
        refresh_tasks_and_history(&engine, &storage, &ns, history_limit, &tx).await;
    });
}

pub(super) async fn mark_task_completed_if_still_queued(
    storage: &StorageHandle,
    id: tdl_core::TransferId,
) {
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

pub(super) fn forward_resume_url(task: &tdl_core::TransferTask) -> Option<String> {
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

pub(super) async fn refresh_tasks_and_history(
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

pub(super) async fn load_dialogs(
    engine: &EngineHandle,
    ns: &Namespace,
    tx: &mpsc::Sender<WorkerUpdate>,
) {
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

pub(super) async fn refresh_network_metrics(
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

pub(super) async fn refresh_network(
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

pub(super) async fn refresh_accounts(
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
