use std::sync::Arc;
use std::time::Duration;

use tdl_core::{
    AppConfig, AppProfile, DESKTOP_APP_HASH, DESKTOP_APP_ID, Namespace, ProxyConfig, StorageConfig,
    parse_go_duration,
};
use tdl_engine::{EngineConfig, EngineError, EngineHandle};
use tdl_protocol::{GrammersBackend, MediaPool, MtprotoBackend, TdlSession};
use tdl_storage::{
    SecretBackendKind, SecretBackendMode, SecretStore, StorageError, StorageHandle, StorageOptions,
};

use crate::cli::GlobalArgs;
use crate::exit_code::CliError;

/// Controls whether `bootstrap_engine` allows unauthenticated namespaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapMode {
    /// Opens SQLite + SecretStore + lazy GrammersBackend without requiring an existing session.
    /// Does not trigger network RPCs on its own.
    AllowUnauthenticated,
    /// Requires an authenticated session for the active namespace; fails fast with `AuthError`
    /// if no session exists.
    RequireAuth,
}

/// Builds a validated [`AppConfig`] with precedence: `CLI > TDL_* env > defaults`.
pub fn build_app_config(globals: &GlobalArgs) -> Result<AppConfig, CliError> {
    build_app_config_with(globals, |k| std::env::var(k).ok())
}

/// Pure testable variant of [`build_app_config`] using a custom env lookup closure.
pub fn build_app_config_with<F>(globals: &GlobalArgs, get_env: F) -> Result<AppConfig, CliError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut app = AppConfig::default();
    app.apply_env_with(&get_env)?;

    let api_id_env = get_env("TDL_API_ID");
    let api_hash_env = get_env("TDL_API_HASH");
    let id_trimmed = api_id_env.as_deref().map(str::trim).unwrap_or("");
    let hash_trimmed = api_hash_env.as_deref().map(str::trim).unwrap_or("");

    match (!id_trimmed.is_empty(), !hash_trimmed.is_empty()) {
        (false, false) => {}
        (true, false) => {
            let _ = parse_positive_api_id(id_trimmed)?;
            return Err(CliError::Usage(
                "TDL_API_HASH must be set and non-empty when TDL_API_ID is set".to_string(),
            ));
        }
        (false, true) => {
            return Err(CliError::Usage(
                "TDL_API_ID must be set and non-empty when TDL_API_HASH is set".to_string(),
            ));
        }
        (true, true) => {
            let api_id = parse_positive_api_id(id_trimmed)?;
            app.app_profile = AppProfile::custom(api_id, hash_trimmed)?;
        }
    }

    if let Some(ref ns) = globals.ns {
        app.namespace = Namespace::new(ns.trim())?;
    }
    if let Some(ref storage) = globals.storage
        && !storage.trim().is_empty()
    {
        app.storage = StorageConfig::parse(storage)?;
    }
    if let Some(ref proxy) = globals.proxy
        && !proxy.trim().is_empty()
    {
        app.proxy = ProxyConfig::from_url(proxy)?;
    }
    if let Some(ref ntp) = globals.ntp {
        let trimmed = ntp.trim();
        app.ntp_server = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
    }
    if let Some(ref timeout) = globals.reconnect_timeout
        && !timeout.trim().is_empty()
    {
        let dur = parse_go_duration(timeout)?;
        app.reconnect_timeout = if dur.is_zero() { None } else { Some(dur) };
    }
    if let Some(threads) = globals.threads {
        app.threads = threads;
    }
    if let Some(limit) = globals.limit {
        app.limit = limit;
    }
    if let Some(pool) = globals.pool {
        app.pool_size = pool;
    }
    if let Some(ref delay) = globals.delay
        && !delay.trim().is_empty()
    {
        app.delay = parse_go_duration(delay)?;
    }
    if let Some(size) = globals.size {
        app.part_size = size;
    }
    if let Some(ref tpl) = globals.template
        && !tpl.trim().is_empty()
    {
        app.dl_template = tpl.clone();
    }
    if globals.debug || globals.verbose {
        app.debug = true;
    }
    if globals.disable_progress_ps {
        app.disable_progress_ps = true;
    }

    app.sync_proxy_ca()?;
    app.validate()?;
    Ok(app)
}

fn parse_positive_api_id(raw: &str) -> Result<i32, CliError> {
    let api_id: i32 = raw
        .parse()
        .map_err(|e| CliError::Usage(format!("invalid TDL_API_ID '{raw}': {e}")))?;
    if api_id <= 0 {
        return Err(CliError::Usage(format!(
            "invalid TDL_API_ID '{raw}': must be > 0"
        )));
    }
    Ok(api_id)
}

/// Maximum time spent flushing storage and closing backend connections when exiting on `SIGINT`/`SIGTERM`.
pub const SIGNAL_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

/// Active bootstrapped engine and backend handles for clean shutdown.
#[derive(Debug)]
pub struct BootstrappedEngine {
    pub engine: EngineHandle,
    pub backend: Arc<GrammersBackend>,
    pub app: AppConfig,
}

impl BootstrappedEngine {
    pub async fn shutdown(self) -> Result<(), CliError> {
        let res = self.engine.shutdown().await;
        self.backend.shutdown().await;
        res?;
        Ok(())
    }

    pub async fn shutdown_bounded(self, timeout: Duration) -> Result<(), CliError> {
        match tokio::time::timeout(timeout, self.shutdown()).await {
            Ok(res) => res,
            Err(_) => Ok(()),
        }
    }
}

/// Opens `StorageHandle`, `SecretStore`, performs legacy auto-import/reconciliation,
/// rehydrates any stored session for `app.namespace`, and opens `EngineHandle`.
pub async fn bootstrap_engine(
    app: AppConfig,
    mode: BootstrapMode,
    skip_ntp_sync: bool,
) -> Result<BootstrappedEngine, CliError> {
    bootstrap_engine_with_reconcile(app, mode, skip_ntp_sync, true).await
}

/// Opens `StorageHandle`, `SecretStore`, performs legacy auto-import (and optional startup
/// reconciliation), rehydrates any stored session for `app.namespace`, and opens `EngineHandle`.
pub async fn bootstrap_engine_with_reconcile(
    app: AppConfig,
    mode: BootstrapMode,
    skip_ntp_sync: bool,
    run_reconcile: bool,
) -> Result<BootstrappedEngine, CliError> {
    let mut app_for_engine = app;
    let mut storage =
        StorageHandle::open(StorageOptions::in_data_dir(&app_for_engine.data_dir)).await?;
    let secrets = {
        let auto = SecretStore::open_auto(&app_for_engine.data_dir)?;
        if auto.status().active_backend == SecretBackendKind::OsKeyring
            && matches!(
                auto.list_account_namespaces(),
                Err(StorageError::SecretStoreUnavailable(_))
            )
        {
            SecretStore::open(
                &app_for_engine.data_dir,
                SecretBackendMode::EncryptedFileOnly,
            )?
        } else {
            auto
        }
    };

    // Ensure legacy Go data.kv / bolt auto-import runs before checking session rehydration
    // when storage is empty! To do that without failing on RequireAuth before auto-import,
    // check whether session exists first, or run auto-import if storage has no namespaces yet.
    let loaded = storage
        .load_session_rehydrated(&secrets, &app_for_engine.namespace)
        .await?;

    let (session, loaded_creds) = match loaded {
        Some((snapshot, creds)) => (Arc::new(TdlSession::from_snapshot(snapshot)), Some(creds)),
        None => {
            // Check if legacy auto-import would populate this namespace before failing auth.
            let temp_cfg = EngineConfig::from_app_config(app_for_engine.clone())?;
            let temp_backend_cfg = temp_cfg.to_backend_config();
            let temp_session = Arc::new(TdlSession::default());
            let temp_backend =
                Arc::new(GrammersBackend::connect(temp_session, temp_backend_cfg).await?);
            let mut engine_cfg_no_ntp = temp_cfg;
            if skip_ntp_sync {
                engine_cfg_no_ntp.app.ntp_server = None;
            }
            let temp_engine = EngineHandle::open(
                engine_cfg_no_ntp,
                storage.clone(),
                secrets.clone(),
                Arc::clone(&temp_backend) as Arc<dyn MtprotoBackend>,
                Arc::clone(&temp_backend) as Arc<dyn MediaPool>,
            )
            .await?;
            let _ = temp_engine.auto_import_legacy_on_startup().await;
            if run_reconcile {
                let _ = temp_engine.reconcile_on_startup().await;
            }

            // Re-check session after auto-import.
            let reloaded = storage
                .load_session_rehydrated(&secrets, &app_for_engine.namespace)
                .await?;
            match reloaded {
                Some((snapshot, creds)) => {
                    let _ = temp_engine.shutdown().await;
                    temp_backend.shutdown().await;
                    storage =
                        StorageHandle::open(StorageOptions::in_data_dir(&app_for_engine.data_dir))
                            .await?;
                    (Arc::new(TdlSession::from_snapshot(snapshot)), Some(creds))
                }
                None => {
                    if mode == BootstrapMode::RequireAuth {
                        let _ = temp_engine.shutdown().await;
                        temp_backend.shutdown().await;
                        return Err(CliError::Engine(EngineError::AuthError(format!(
                            "not logged in for namespace '{}'; run `tdl login` first",
                            app_for_engine.namespace
                        ))));
                    }
                    // If ntp was skipped or already synced on temp_engine, reuse or reopen cleanly.
                    return Ok(BootstrappedEngine {
                        engine: temp_engine,
                        backend: temp_backend,
                        app: app_for_engine,
                    });
                }
            }
        }
    };

    if let Some(creds) = loaded_creds
        && matches!(app_for_engine.app_profile, AppProfile::Builtin { .. })
        && creds.app_id > 0
        && !creds.app_hash.trim().is_empty()
    {
        if creds.app_id == DESKTOP_APP_ID && creds.app_hash.as_str() == DESKTOP_APP_HASH {
            app_for_engine.app_profile = AppProfile::desktop();
        } else if let Ok(profile) = AppProfile::custom(creds.app_id, creds.app_hash.as_str()) {
            app_for_engine.app_profile = profile;
        }
    }

    let mut cfg = EngineConfig::from_app_config(app_for_engine.clone())?;
    if skip_ntp_sync {
        cfg.app.ntp_server = None;
    }
    let backend_cfg = cfg.to_backend_config();
    let backend = Arc::new(GrammersBackend::connect(session, backend_cfg).await?);
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn MediaPool>,
    )
    .await?;
    let _ = engine.auto_import_legacy_on_startup().await;
    if run_reconcile {
        let _ = engine.reconcile_on_startup().await;
    }

    Ok(BootstrappedEngine {
        engine,
        backend,
        app: app_for_engine,
    })
}
