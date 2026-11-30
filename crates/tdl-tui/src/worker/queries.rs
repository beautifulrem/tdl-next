//! Read-side refresh helpers that publish namespace-tagged `WorkerUpdate`s.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::task::JoinSet;

use crate::state::WorkerUpdate;

use super::Ctx;

pub(super) struct InFlightReset(pub(super) Arc<AtomicBool>);

impl Drop for InFlightReset {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Coalesces view refresh requests: concurrent requests collapse into at most one trailing
/// rerun, and the last request is never lost even when it lands mid-refresh.
#[derive(Default)]
pub(super) struct RefreshGate {
    running: AtomicBool,
    dirty: AtomicBool,
}

/// Clears `running` if the refresh loop is dropped (e.g. aborted) while it still owns it.
struct RunningReset(Option<Arc<RefreshGate>>);

impl Drop for RunningReset {
    fn drop(&mut self) {
        if let Some(gate) = &self.0 {
            gate.running.store(false, Ordering::Release);
        }
    }
}

impl RefreshGate {
    /// Marks the view dirty and starts a refresh loop unless one is running; a running
    /// loop picks the request up and runs once more, so the last request is never lost
    /// and concurrent requests collapse into at most one trailing rerun.
    pub(super) fn request<F, Fut>(self: &Arc<Self>, tasks: &mut JoinSet<()>, job: F)
    where
        F: Fn() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.dirty.store(true, Ordering::Release);
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let gate = Arc::clone(self);
        // Created before the spawn so aborting the task before it is ever polled still
        // drops the guard and clears `running`.
        let reset = RunningReset(Some(Arc::clone(self)));
        tasks.spawn(async move {
            let mut reset = reset;
            loop {
                while gate.dirty.swap(false, Ordering::AcqRel) {
                    job().await;
                }
                gate.running.store(false, Ordering::Release);
                // Close the lost-wakeup race: a request that landed after the last swap
                // but before `running` was cleared has spawned no loop of its own yet.
                if gate.dirty.load(Ordering::Acquire)
                    && gate
                        .running
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    continue;
                }
                // `running` is released (and may already belong to a newer loop).
                reset.0 = None;
                break;
            }
        });
    }
}

pub(super) async fn refresh_tasks_and_history(c: &Ctx) {
    match c.storage.list_tasks(Some(&c.ns), None).await {
        Ok(tasks) => {
            let _ =
                c.tx.send(WorkerUpdate::TasksLoaded {
                    namespace: c.ns.clone(),
                    tasks,
                })
                .await;
        }
        Err(err) => {
            let _ =
                c.tx.send(WorkerUpdate::StatusBanner {
                    is_error: true,
                    message: format!("Failed to list tasks: {err}"),
                })
                .await;
        }
    }

    match c.storage.query_history(&c.ns, c.history_limit).await {
        Ok(history) => {
            let _ =
                c.tx.send(WorkerUpdate::HistoryLoaded {
                    namespace: c.ns.clone(),
                    history,
                })
                .await;
        }
        Err(err) => {
            let _ =
                c.tx.send(WorkerUpdate::StatusBanner {
                    is_error: true,
                    message: format!("Failed to query history: {err}"),
                })
                .await;
        }
    }

    let _ = c.engine.pool_metrics().await;
}

pub(super) async fn load_dialogs(c: &Ctx) {
    match c.engine.backend().list_dialogs().await {
        Ok(dialogs) => {
            let _ =
                c.tx.send(WorkerUpdate::DialogsLoaded {
                    namespace: c.ns.clone(),
                    dialogs,
                    error: None,
                })
                .await;
        }
        Err(err) => {
            let _ =
                c.tx.send(WorkerUpdate::DialogsLoaded {
                    namespace: c.ns.clone(),
                    dialogs: Vec::new(),
                    error: Some(err.to_string()),
                })
                .await;
        }
    }
}

pub(super) async fn refresh_network_metrics(c: &Ctx) {
    let pool = c.engine.pool_metrics().await;
    let ntp_offset_ms = c.engine.ntp_offset_ms();
    let _ =
        c.tx.send(WorkerUpdate::NetworkMetricsLoaded {
            namespace: c.ns.clone(),
            pool,
            ntp_offset_ms,
        })
        .await;
}

pub(super) async fn refresh_network(c: &Ctx, ntp_probe: Option<&str>) {
    let pool = c.engine.pool_metrics().await;
    let ntp_offset_ms = c.engine.ntp_offset_ms();
    let effective_probe = ntp_probe.or(c.engine.config().app.ntp_server.as_deref());
    match c.engine.doctor_diagnostics(effective_probe).await {
        Ok(mut report) => {
            if report.config.ntp_server.is_none()
                && let Some(server) = ntp_probe
            {
                report.config.ntp_server = Some(server.to_string());
                report.ntp.configured_server = Some(server.to_string());
            }
            let _ =
                c.tx.send(WorkerUpdate::NetworkDiagnosticsLoaded {
                    namespace: c.ns.clone(),
                    pool,
                    ntp_offset_ms,
                    doctor: Some(Box::new(report)),
                    error: None,
                })
                .await;
        }
        Err(err) => {
            let _ =
                c.tx.send(WorkerUpdate::NetworkDiagnosticsLoaded {
                    namespace: c.ns.clone(),
                    pool,
                    ntp_offset_ms,
                    doctor: None,
                    error: Some(err.to_string()),
                })
                .await;
        }
    }
}

pub(super) async fn refresh_accounts(c: &Ctx) {
    let accounts_res = c.engine.list_accounts().await;
    let namespaces_res = c.storage.list_namespaces().await;
    match (accounts_res, namespaces_res) {
        (Ok(accounts), Ok(namespaces)) => {
            let _ =
                c.tx.send(WorkerUpdate::AccountsLoaded {
                    accounts,
                    namespaces,
                    error: None,
                })
                .await;
        }
        (Ok(accounts), Err(err)) => {
            let _ =
                c.tx.send(WorkerUpdate::AccountsLoaded {
                    accounts,
                    namespaces: Vec::new(),
                    error: Some(err.to_string()),
                })
                .await;
        }
        (Err(err), Ok(namespaces)) => {
            let _ =
                c.tx.send(WorkerUpdate::AccountsLoaded {
                    accounts: Vec::new(),
                    namespaces,
                    error: Some(err.to_string()),
                })
                .await;
        }
        (Err(err1), Err(err2)) => {
            let _ =
                c.tx.send(WorkerUpdate::AccountsLoaded {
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::time::Duration;

    use tokio::sync::Notify;
    use tokio::task::JoinSet;

    use super::RefreshGate;

    #[tokio::test]
    async fn requests_during_a_running_job_collapse_into_one_trailing_rerun() {
        let gate = Arc::new(RefreshGate::default());
        let runs = Arc::new(AtomicUsize::new(0));
        let block_first = Arc::new(Notify::new());
        let mut tasks = JoinSet::new();

        let job = {
            let runs = Arc::clone(&runs);
            let block_first = Arc::clone(&block_first);
            move || {
                let runs = Arc::clone(&runs);
                let block_first = Arc::clone(&block_first);
                async move {
                    if runs.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                        block_first.notified().await;
                    }
                }
            }
        };

        gate.request(&mut tasks, job.clone());
        // Let the first loop start and block inside the job.
        tokio::task::yield_now().await;
        for _ in 0..5 {
            gate.request(&mut tasks, job.clone());
        }
        tokio::task::yield_now().await;
        assert_eq!(runs.load(AtomicOrdering::SeqCst), 1, "job still blocked");

        block_first.notify_one();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while runs.load(AtomicOrdering::SeqCst) < 2 && std::time::Instant::now() < deadline {
            tokio::task::yield_now().await;
        }
        while let Some(res) = tasks.join_next().await {
            res.expect("refresh loop finishes");
        }
        assert_eq!(
            runs.load(AtomicOrdering::SeqCst),
            2,
            "five mid-run requests must collapse into exactly one trailing rerun"
        );

        // (b) a request after the loop finished runs again.
        gate.request(&mut tasks, job);
        while let Some(res) = tasks.join_next().await {
            res.expect("refresh loop finishes");
        }
        assert_eq!(runs.load(AtomicOrdering::SeqCst), 3);
    }

    #[tokio::test]
    async fn aborting_an_unpolled_refresh_loop_clears_running() {
        let gate = Arc::new(RefreshGate::default());
        let mut tasks = JoinSet::new();
        gate.request(&mut tasks, || async move {
            std::future::pending::<()>().await;
        });
        // Abort before the task is ever polled: the drop guard must still clear `running`.
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}

        let runs = Arc::new(AtomicUsize::new(0));
        let job = {
            let runs = Arc::clone(&runs);
            move || {
                let runs = Arc::clone(&runs);
                async move {
                    runs.fetch_add(1, AtomicOrdering::SeqCst);
                }
            }
        };
        gate.request(&mut tasks, job);
        while let Some(res) = tasks.join_next().await {
            res.expect("refresh loop finishes");
        }
        assert!(
            runs.load(AtomicOrdering::SeqCst) >= 1,
            "a request after the abort must run"
        );
    }
}
