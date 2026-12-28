//! Rebuilds `EngineHandle` + `GrammersBackend` for a namespace without stranding the worker.

use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;

use tdl_core::Namespace;
use tdl_engine::{EngineError, EngineHandle};
use tdl_protocol::GrammersBackend;

use super::queries::{
    load_dialogs, refresh_accounts, refresh_network_metrics, refresh_tasks_and_history,
};
use super::{Worker, format_engine_error, format_storage_error, quiesce_worker_tasks};
use crate::state::WorkerUpdate;

/// Bounded wait for in-flight tasks to wind down after cancellation before
/// remaining tasks are aborted during a namespace switch or logout.
const QUIESCE_DRAIN: Duration = Duration::from_secs(2);

impl Worker {
    /// Opens a fresh engine and backend for `ns` with its own saved backend.
    /// Each step races the worker's cancel token, so quitting never waits on a reconnect.
    pub(super) async fn build_engine_for(
        &self,
        ns: &Namespace,
    ) -> Result<(Arc<EngineHandle>, Arc<GrammersBackend>), String> {
        self.ctx
            .engine
            .reopen_for_namespace(ns, &self.base_app_profile, self.ntp.clone(), &self.cancel)
            .await
            .map(|(engine, backend)| (Arc::new(engine), backend))
            .map_err(|err| match err {
                EngineError::Canceled => "worker canceled".to_string(),
                other => format_engine_error(&other),
            })
    }

    /// Rebuilds the engine/backend for `ns` and swaps it in, optionally flushing resolved peers
    /// and quiescing in-flight tasks before the swap.
    pub(super) async fn reconnect_namespace(
        &mut self,
        ns: &Namespace,
        flush_and_quiesce: bool,
    ) -> ControlFlow<(), Result<(), String>> {
        if flush_and_quiesce {
            self.ctx.engine.persist_resolved_peers().await;
            if let Err(err) = self.ctx.storage.flush().await {
                return ControlFlow::Continue(Err(format!(
                    "could not save pending changes: {}",
                    format_storage_error(err)
                )));
            }
        }
        let (engine, backend) = match self.build_engine_for(ns).await {
            Ok(pair) => pair,
            Err(_) if self.cancel.is_cancelled() => return ControlFlow::Break(()),
            Err(err) => return ControlFlow::Continue(Err(err)),
        };
        if flush_and_quiesce {
            self.quiesce().await;
        }
        if self.cancel.is_cancelled() {
            backend.shutdown().await;
            return ControlFlow::Break(());
        }
        if let Some(previous) = self.managed_backend.replace(backend) {
            previous.shutdown().await;
        }
        self.events = engine.subscribe();
        self.ctx.engine = engine;
        ControlFlow::Continue(Ok(()))
    }

    pub(super) async fn switch_namespace(&mut self, ns: Namespace) -> ControlFlow<()> {
        let update = match self.reconnect_namespace(&ns, true).await? {
            Ok(()) => {
                self.ctx.ns = ns.clone();
                WorkerUpdate::SessionOpened { namespace: ns }
            }
            Err(err) => WorkerUpdate::NamespaceSwitchFailed {
                active_namespace: self.ctx.ns.clone(),
                message: format!("Failed to switch engine to '{ns}': {err}"),
                requested: ns,
            },
        };
        self.ctx.send(update).await;
        // Reload the active namespace even when the attempted switch failed.
        self.spawn(|c| async move {
            refresh_tasks_and_history(&c).await;
            refresh_network_metrics(&c).await;
            c.send_snapshot().await;
            refresh_accounts(&c).await;
            load_dialogs(&c).await;
        });
        ControlFlow::Continue(())
    }

    /// Winds down this engine's background work before the engine is replaced.
    pub(super) async fn quiesce(&mut self) {
        std::mem::replace(&mut self.ctx.ns_cancel, self.cancel.child_token()).cancel();
        quiesce_worker_tasks(
            &mut self.tasks,
            &self.ctx,
            QUIESCE_DRAIN,
            Some(&self.cancel),
        )
        .await;
    }
}
