//! Rebuilds `EngineHandle` + `GrammersBackend` for a namespace without stranding the worker.

use std::sync::Arc;

use tdl_core::Namespace;
use tdl_engine::{EngineError, EngineHandle, OpenNamespaceOptions};
use tdl_protocol::GrammersBackend;

use super::Worker;

impl Worker {
    /// Opens a fresh engine and backend for `ns` from the active engine's config and secrets.
    /// Each step races the worker's cancel token, so quitting never waits on a reconnect.
    pub(super) async fn build_engine_for(
        &self,
        ns: &Namespace,
    ) -> Result<(Arc<EngineHandle>, Arc<GrammersBackend>), String> {
        let mut cfg = self.ctx.engine.config().clone();
        cfg.app.namespace = ns.clone();
        cfg.app.app_profile = self.base_app_profile.clone();
        cfg.app.ntp_server = self.ntp.clone();

        EngineHandle::open_for_namespace(
            cfg,
            self.ctx.storage.clone(),
            self.ctx.engine.secrets().clone(),
            OpenNamespaceOptions {
                require_auth: false,
                fallback_without_ntp: true,
            },
            &self.cancel,
        )
        .await
        .map(|(engine, backend)| (Arc::new(engine), backend))
        .map_err(|err| match err {
            EngineError::Canceled => "worker canceled".to_string(),
            other => other.to_string(),
        })
    }
}
