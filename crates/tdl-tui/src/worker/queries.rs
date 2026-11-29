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
    let reset = InFlightReset(Arc::clone(in_flight));
    bg_tasks.spawn(async move {
        let _reset = reset;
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

#[cfg(test)]
mod tests {
    use super::*;
    use tdl_core::AppConfig;
    use tdl_engine::EngineConfig;
    use tdl_protocol::{BackendConfig, GrammersBackend, MediaPool, MtprotoBackend, TdlSession};
    use tdl_storage::{SecretBackendMode, SecretStore, StorageOptions};

    #[tokio::test]
    async fn aborting_unpolled_tasks_refresh_resets_in_flight_guard() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().join("state");
        let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
            .await
            .expect("open storage");
        let secrets = SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly)
            .expect("open secrets");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let closed_addr = listener.local_addr().expect("addr");
        drop(listener);

        let app = AppConfig {
            data_dir,
            mtproto_endpoint: Some(closed_addr),
            ..AppConfig::default()
        };
        let session = Arc::new(TdlSession::new(1));
        session.set_dc_endpoint(1, closed_addr, None, false, false);
        let backend = Arc::new(
            GrammersBackend::connect(
                session,
                BackendConfig {
                    endpoint_override: Some((1, closed_addr)),
                    ..BackendConfig::default()
                },
            )
            .await
            .expect("connect offline backend"),
        );
        let engine = Arc::new(
            EngineHandle::open(
                EngineConfig::from_app_config(app).expect("engine cfg"),
                storage.clone(),
                secrets,
                Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
                Arc::clone(&backend) as Arc<dyn MediaPool>,
            )
            .await
            .expect("open engine"),
        );

        let mut bg_tasks = JoinSet::new();
        let in_flight = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = mpsc::channel(16);

        // Spawn and immediately abort on the current_thread runtime with zero `.await` yields,
        // guaranteeing the task is still in `Unresumed` state when aborted.
        spawn_coalesced_tasks_refresh(
            &mut bg_tasks,
            &in_flight,
            Arc::clone(&engine),
            storage.clone(),
            Namespace::default(),
            16,
            tx.clone(),
        );
        assert!(in_flight.load(Ordering::Acquire));
        bg_tasks.abort_all();
        while bg_tasks.join_next().await.is_some() {}
        assert!(
            !in_flight.load(Ordering::Acquire),
            "unpolled task abort must still drop InFlightReset and clear in_flight"
        );

        // Verify a subsequent RefreshTasks tick can still spawn and complete cleanly.
        spawn_coalesced_tasks_refresh(
            &mut bg_tasks,
            &in_flight,
            Arc::clone(&engine),
            storage.clone(),
            Namespace::default(),
            16,
            tx,
        );
        while let Some(res) = bg_tasks.join_next().await {
            res.expect("refresh task succeeds");
        }
        assert!(!in_flight.load(Ordering::Acquire));
        assert!(rx.try_recv().is_ok(), "subsequent refresh must emit update");

        drop(engine);
        storage.shutdown().await.expect("shutdown storage");
        backend.shutdown().await;
    }
}
