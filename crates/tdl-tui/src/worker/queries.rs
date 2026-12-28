//! Read-side refresh helpers that publish namespace-tagged `WorkerUpdate`s.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tdl_protocol::{HistoryQuery, PeerRefData};
use tokio::task::JoinSet;

use crate::state::WorkerUpdate;

use super::{Ctx, format_engine_error, format_storage_error};

/// A late request must not overwrite a newer refresh of the same view.
/// Lock registration and publication, leaving network requests concurrent.
#[derive(Default)]
pub(super) struct RefreshOrder(tokio::sync::Mutex<u64>);

impl RefreshOrder {
    async fn begin(&self) -> u64 {
        let mut latest = self.0.lock().await;
        *latest = latest.wrapping_add(1);
        *latest
    }

    async fn publish(&self, request: u64, c: &Ctx, update: WorkerUpdate) {
        let latest = self.0.lock().await;
        if request == *latest {
            c.send(update).await;
        }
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
        self.dirty.store(true, Ordering::SeqCst);
        if self
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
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
                while gate.dirty.swap(false, Ordering::SeqCst) {
                    job().await;
                }
                gate.running.store(false, Ordering::SeqCst);
                // Close the lost-wakeup race: a request that landed after the last swap
                // but before `running` was cleared has spawned no loop of its own yet.
                if gate.dirty.load(Ordering::SeqCst)
                    && gate
                        .running
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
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
    // Bitmap flushes can advance progress without changing the task timestamp.
    // Serialize reads through publication, including refreshes after commands,
    // so a slower earlier poll cannot overwrite a newer sample or a real reset.
    let _order = c.task_refresh.lock().await;
    match c.storage.list_unfinished_tasks(Some(&c.ns)).await {
        Ok(tasks) => {
            let namespace = c.ns.clone();
            c.send(WorkerUpdate::TasksLoaded { namespace, tasks }).await;
        }
        Err(err) => {
            c.banner(
                true,
                format!("Failed to list tasks: {}", format_storage_error(err)),
            )
            .await
        }
    }

    match c.storage.query_history(&c.ns, c.history_limit).await {
        Ok(history) => {
            let namespace = c.ns.clone();
            c.send(WorkerUpdate::HistoryLoaded { namespace, history })
                .await;
        }
        Err(err) => {
            c.banner(
                true,
                format!("Failed to query history: {}", format_storage_error(err)),
            )
            .await
        }
    }
}

pub(super) async fn load_chat_media(c: &Ctx, peer: PeerRefData, is_forum: bool, before: i32) {
    let (topics, topic_error) = if before == 0 && is_forum {
        match c.engine.list_forum_topics(&peer, &c.ns_cancel).await {
            Ok(topics) => (topics, None),
            Err(err) if err.is_canceled() => return,
            Err(err) => (Vec::new(), Some(format_engine_error(&err))),
        }
    } else {
        (Vec::new(), None)
    };
    let query = HistoryQuery {
        offset_id: before,
        limit: 50,
        ..HistoryQuery::default()
    };
    let (messages, error) = match c.engine.get_history(&peer, query, &c.ns_cancel).await {
        Ok(messages) => (messages, None),
        Err(err) if err.is_canceled() => return,
        Err(err) => (Vec::new(), Some(format_engine_error(&err))),
    };
    c.send(WorkerUpdate::ChatMediaLoaded {
        before,
        namespace: c.ns.clone(),
        peer,
        topics,
        messages,
        error,
    })
    .await;
    if let Some(err) = topic_error
        && c.engine.ensure_current_session().await.is_ok()
    {
        c.banner(true, format!("Failed to load forum topics: {err}"))
            .await;
    }
}

pub(super) async fn load_dialogs(c: &Ctx) {
    let request = c.dialog_refresh.begin().await;
    let (dialogs, error) = match c.engine.list_dialogs(&c.ns_cancel).await {
        Ok(dialogs) => (dialogs, None),
        Err(err) if err.is_canceled() => return,
        Err(err) => (Vec::new(), Some(format_engine_error(&err))),
    };
    c.dialog_refresh
        .publish(
            request,
            c,
            WorkerUpdate::DialogsLoaded {
                namespace: c.ns.clone(),
                dialogs,
                error,
            },
        )
        .await;
}

pub(super) async fn refresh_network_metrics(c: &Ctx) {
    let pool = c.engine.pool_metrics().await;
    let ntp_offset_ms = c.engine.ntp_offset_ms();
    c.send(WorkerUpdate::NetworkMetricsLoaded {
        namespace: c.ns.clone(),
        pool,
        ntp_offset_ms,
    })
    .await;
}

pub(super) async fn refresh_network(c: &Ctx, ntp_probe: Option<&str>) {
    let request = c.diagnostic_refresh.begin().await;
    let effective_probe = ntp_probe.or(c.engine.config().app.ntp_server.as_deref());
    let (doctor, error) = match c.engine.doctor_diagnostics(effective_probe).await {
        Ok(mut report) => {
            if report.config.ntp_server.is_none()
                && let Some(server) = ntp_probe
            {
                report.config.ntp_server = Some(server.to_string());
                report.ntp.configured_server = Some(server.to_string());
            }
            (Some(Box::new(report)), None)
        }
        Err(err) => (None, Some(format_engine_error(&err))),
    };
    let ntp_offset_ms = doctor
        .as_ref()
        .and_then(|d| d.ntp.probe_offset_ms)
        .or_else(|| c.engine.ntp_offset_ms());
    let pool = c.engine.pool_metrics().await;
    c.diagnostic_refresh
        .publish(
            request,
            c,
            WorkerUpdate::NetworkDiagnosticsLoaded {
                namespace: c.ns.clone(),
                pool,
                ntp_offset_ms,
                doctor,
                error,
            },
        )
        .await;
}

pub(super) async fn refresh_accounts(c: &Ctx) {
    let request = c.account_refresh.begin().await;
    let (accounts_res, namespaces_res) = tokio::join!(
        c.engine.list_accounts_with_warnings(),
        c.storage.list_namespaces_with_revisions()
    );
    let (accounts, mut warnings) =
        accounts_res.unwrap_or_else(|err| (Vec::new(), vec![format_engine_error(&err)]));
    if let Err(err) = &namespaces_res {
        warnings.push(
            tdl_engine::EngineError::Storage(err.to_string())
                .diagnostic()
                .compact(),
        );
    }
    let error = (!warnings.is_empty()).then(|| warnings.join("; "));
    // Authentication is read separately from the key store. If it raced a
    // profile replacement, never attach a new revision to an older identity.
    let identities: std::collections::HashMap<_, _> = accounts
        .iter()
        .map(|a| (&a.namespace, (a.user_id, a.updated_at_ms)))
        .collect();
    let mut revisions = std::collections::HashMap::new();
    let namespaces: Vec<_> = namespaces_res
        .unwrap_or_default()
        .into_iter()
        .map(|(row, revision)| {
            if identities
                .get(&row.namespace)
                .is_none_or(|identity| *identity == (row.user_id, row.updated_at_ms))
            {
                revisions.insert(row.namespace.clone(), revision);
            }
            row
        })
        .collect();
    c.account_refresh
        .publish(
            request,
            c,
            WorkerUpdate::AccountsLoaded {
                accounts,
                namespaces,
                revisions,
                error,
            },
        )
        .await;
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
