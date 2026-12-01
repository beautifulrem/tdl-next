//! Rebuilds `EngineHandle` + `GrammersBackend` for a namespace without stranding the worker.

use std::sync::Arc;

use tdl_core::{AppProfile, DESKTOP_APP_HASH, DESKTOP_APP_ID, Namespace};
use tdl_engine::EngineHandle;
use tdl_protocol::{GrammersBackend, MediaPool, MtprotoBackend, TdlSession};

use super::Worker;

impl Worker {
    /// Opens a fresh engine and backend for `ns` from the active engine's config and secrets.
    /// Each step races the worker's cancel token, so quitting never waits on a reconnect.
    pub(super) async fn build_engine_for(
        &self,
        ns: &Namespace,
    ) -> Result<(Arc<EngineHandle>, Arc<GrammersBackend>), String> {
        let cancel = &self.cancel;
        let storage = &self.ctx.storage;
        let secrets = self.ctx.engine.secrets();
        let loaded = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err("worker canceled".to_string()),
            res = storage.load_session_rehydrated(secrets, ns) => res.map_err(|e| e.to_string())?,
        };

        let mut cfg = self.ctx.engine.config().clone();
        cfg.app.namespace = ns.clone();
        cfg.app.app_profile = self.base_app_profile.clone();
        cfg.app.ntp_server = self.ntp.clone();

        let session = match loaded {
            Some((snapshot, creds)) => {
                if matches!(cfg.app.app_profile, AppProfile::Builtin { .. })
                    && creds.app_id > 0
                    && !creds.app_hash.trim().is_empty()
                {
                    if creds.app_id == DESKTOP_APP_ID && creds.app_hash.as_str() == DESKTOP_APP_HASH
                    {
                        cfg.app.app_profile = AppProfile::desktop();
                    } else if let Ok(profile) =
                        AppProfile::custom(creds.app_id, creds.app_hash.as_str())
                    {
                        cfg.app.app_profile = profile;
                    }
                }
                Arc::new(TdlSession::from_snapshot(snapshot))
            }
            None => {
                if let Some(addr) = cfg.app.mtproto_endpoint {
                    let s = TdlSession::new(1);
                    s.set_dc_endpoint(1, addr, None, false, false);
                    Arc::new(s)
                } else {
                    Arc::new(TdlSession::default())
                }
            }
        };

        let backend_cfg = cfg.to_backend_config();
        let connected = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err("worker canceled".to_string()),
            res = GrammersBackend::connect(session, backend_cfg) => res.map_err(|e| e.to_string())?,
        };
        let backend = Arc::new(connected);

        let open_fut = async {
            let open_res = EngineHandle::open(
                cfg.clone(),
                storage.clone(),
                secrets.clone(),
                Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
                Arc::clone(&backend) as Arc<dyn MediaPool>,
            )
            .await;
            match open_res {
                Ok(eng) => Ok(Arc::new(eng)),
                Err(_) if cfg.app.ntp_server.is_some() => {
                    let mut fallback_cfg = cfg;
                    fallback_cfg.app.ntp_server = None;
                    EngineHandle::open(
                        fallback_cfg,
                        storage.clone(),
                        secrets.clone(),
                        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
                        Arc::clone(&backend) as Arc<dyn MediaPool>,
                    )
                    .await
                    .map(Arc::new)
                }
                Err(err) => Err(err),
            }
        };

        let open_outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                backend.shutdown().await;
                return Err("worker canceled".to_string());
            }
            res = open_fut => res,
        };

        match open_outcome {
            Ok(new_engine) => Ok((new_engine, backend)),
            Err(err) => {
                backend.shutdown().await;
                Err(err.to_string())
            }
        }
    }
}
