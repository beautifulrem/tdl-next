//! Rebuilds `EngineHandle` + `GrammersBackend` for a namespace without stranding the worker.

use std::sync::Arc;

use tdl_core::Namespace;
use tdl_engine::{EngineError, EngineHandle};
use tdl_protocol::GrammersBackend;

use super::Worker;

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
                other => other.to_string(),
            })
    }
}
