use std::sync::Arc;
use std::sync::atomic::AtomicI32;
use std::time::Duration;

use tdl_core::{
    AppConfig, AppProfile, CoreError, Namespace, ProxyConfig, StorageConfig, parse_env_bool,
    parse_go_duration,
};
use tdl_engine::{CancelToken, EngineConfig, EngineError, EngineHandle, OpenNamespaceOptions};
use tdl_protocol::GrammersBackend;
use tdl_storage::{
    SecretBackendKind, SecretBackendMode, SecretStore, StorageError, StorageHandle, StorageOptions,
};

use crate::cli::GlobalArgs;
use crate::commands::cancel_error;
use crate::exit_code::CliError;

/// What a command needs from engine startup in [`bootstrap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapPreset {
    /// Transfers and chat queries: fails fast with `AuthError` when the namespace has no
    /// stored session, measures the configured NTP offset, and reconciles interrupted transfers.
    Transfer,
    /// Login, logout and backups: works without a session (the backend connects lazily and
    /// sends no RPC on its own), skips NTP, and reconciles interrupted transfers.
    Session,
    /// Read-only views (`account ls`, `doctor`, `tui`): works without a session, skips NTP,
    /// and leaves interrupted transfers alone.
    Inspect,
    /// `dl`/`up`/`fwd --dry-run` and `chat ls` require the same stored session and
    /// optional NTP probe as transfers. They leave interrupted transfers alone.
    Preview,
}

impl BootstrapPreset {
    fn require_auth(self) -> bool {
        matches!(self, Self::Transfer | Self::Preview)
    }

    fn probe_ntp(self) -> bool {
        matches!(self, Self::Transfer | Self::Preview)
    }

    fn reconcile(self) -> bool {
        matches!(self, Self::Transfer | Self::Session)
    }
}

/// Builds a validated [`AppConfig`] with precedence: `CLI > TDLN_* env > defaults`, then
/// adopts the system proxy when none was asked for.
///
/// `globals` already holds each flag or, when it is absent, its `TDLN_*` variable (clap
/// reads both); the environment supplies only the variables that have no flag. `update`
/// says the command is `tdln update`, the only one `TDLN_UPDATE_BASE_URL` redirects.
pub async fn build_app_config(globals: &GlobalArgs, update: bool) -> Result<AppConfig, CliError> {
    let get_env = |k: &str| std::env::var(k).ok();
    let mut app = build_app_config_with(globals, get_env)?;
    if should_detect_system_proxy(globals, get_env, update)?
        && let Some(found) = crate::system_proxy::detect_process_async().await
        && let Ok(proxy) = ProxyConfig::from_url(&found.url)
    {
        app.set_proxy(proxy)?;
        crate::system_proxy::remember(found);
    }
    Ok(app)
}

/// System proxy detection runs only when no proxy was asked for (`--proxy`, `TDLN_PROXY`,
/// both of which also accept `direct`), `TDLN_NO_SYSTEM_PROXY` is not true, and no test
/// harness points the traffic at loopback: `TDLN_MTPROTO_ENDPOINT` / `TDLN_TEST_DC_PUBKEY`
/// for Telegram, or `TDLN_UPDATE_BASE_URL` for `tdln update` (which would otherwise send
/// requests for its mock release server through the machine's proxy).
fn should_detect_system_proxy<F>(
    globals: &GlobalArgs,
    get_env: F,
    update: bool,
) -> Result<bool, CliError>
where
    F: Fn(&str) -> Option<String>,
{
    let non_empty = |key: &str| get_env(key).is_some_and(|v| !v.trim().is_empty());
    let opted_out = match get_env("TDLN_NO_SYSTEM_PROXY") {
        Some(v) if !v.trim().is_empty() => parse_env_bool(&v, "TDLN_NO_SYSTEM_PROXY")?,
        _ => false,
    };
    let explicit_proxy = globals
        .proxy
        .as_deref()
        .is_some_and(|v| !v.trim().is_empty());
    let harness = ["TDLN_MTPROTO_ENDPOINT", "TDLN_TEST_DC_PUBKEY"]
        .iter()
        .any(|key| non_empty(key))
        || (update && non_empty("TDLN_UPDATE_BASE_URL"));
    Ok(!explicit_proxy && !opted_out && !harness)
}

/// Builds the [`AppConfig`] for a command from `globals` and `get_env`, the lookup for the
/// variables that have no flag (flag-backed variables arrive through `globals`). Unlike the
/// command path, it never probes for a system proxy.
pub fn build_app_config_with<F>(globals: &GlobalArgs, get_env: F) -> Result<AppConfig, CliError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut app = AppConfig::default();
    app.apply_env_with(&get_env)?;

    let api_id_env = get_env("TDLN_API_ID");
    let api_hash_env = get_env("TDLN_API_HASH");
    let id_trimmed = api_id_env.as_deref().map(str::trim).unwrap_or("");
    let hash_trimmed = api_hash_env.as_deref().map(str::trim).unwrap_or("");

    match (!id_trimmed.is_empty(), !hash_trimmed.is_empty()) {
        (false, false) => {}
        (true, false) => {
            let _ = parse_positive_api_id(id_trimmed)?;
            return Err(CliError::Usage(
                "TDLN_API_HASH must be set and non-empty when TDLN_API_ID is set".to_string(),
            ));
        }
        (false, true) => {
            return Err(CliError::Usage(
                "TDLN_API_ID must be set and non-empty when TDLN_API_HASH is set".to_string(),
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
        // A bad URL is a configuration error, exactly as when it comes from TDLN_PROXY.
        app.proxy = ProxyConfig::from_url(proxy).map_err(CoreError::from)?;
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

/// The stderr warning for `path=` in `--storage` / `TDLN_STORAGE`. The spec is still accepted
/// for compatibility, but the database always lives in the data directory: opening it
/// elsewhere would tighten the permissions of an arbitrary parent directory.
pub(crate) fn storage_path_warning(app: &AppConfig) -> Option<String> {
    let path = app.storage.path.as_ref()?;
    Some(format!(
        "--storage path={} is not supported; the database stays in the data directory {} (set TDLN_DATA_DIR to choose it)",
        path.display(),
        app.data_dir.display()
    ))
}

fn parse_positive_api_id(raw: &str) -> Result<i32, CliError> {
    let api_id: i32 = raw
        .parse()
        .map_err(|e| CliError::Usage(format!("invalid TDLN_API_ID '{raw}': {e}")))?;
    if api_id <= 0 {
        return Err(CliError::Usage(format!(
            "invalid TDLN_API_ID '{raw}': must be > 0"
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
        let Self {
            engine, backend, ..
        } = self;
        let res = engine.shutdown().await;
        backend.shutdown().await;
        res?;
        Ok(())
    }

    #[cfg(feature = "tui")]
    pub async fn shutdown_bounded(self, timeout: Duration) -> Result<(), CliError> {
        match tokio::time::timeout(timeout, self.shutdown()).await {
            Ok(res) => res,
            Err(_) => Ok(()),
        }
    }
}

/// Opens the engine for a command as `preset` describes. `cancel` stops startup
/// and credential lock waits. Commands also pass it to individual operations.
pub async fn bootstrap(
    app: AppConfig,
    preset: BootstrapPreset,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<BootstrappedEngine, CliError> {
    open_engine(app, preset, cancel)
        .await
        .map_err(|err| match err {
            CliError::Engine(EngineError::Canceled) => cancel_error(sig_num),
            other => other,
        })
}

/// Open the local database and secret store without reading the current session.
pub(crate) async fn open_local_stores(
    app: &AppConfig,
    cancel: &CancelToken,
) -> Result<(StorageHandle, SecretStore), CliError> {
    let storage = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(CliError::Engine(EngineError::Canceled)),
        res = StorageHandle::open_with_lock_cancellation(
            StorageOptions::in_data_dir(&app.data_dir), cancel.clone()
        ) => res?,
    };
    let result: Result<SecretStore, CliError> = async {
        let data_dir_secrets = app.data_dir.clone();
        let lock_cancel = cancel.clone();
        let secrets_fut =
            tokio::task::spawn_blocking(move || -> Result<SecretStore, StorageError> {
                let auto = SecretStore::open_auto(&data_dir_secrets)?
                    .with_lock_cancellation(lock_cancel.clone());
                if auto.status().active_backend == SecretBackendKind::OsKeyring
                    && matches!(
                        auto.list_account_namespaces(),
                        Err(StorageError::SecretStoreUnavailable(_))
                    )
                {
                    SecretStore::open(&data_dir_secrets, SecretBackendMode::EncryptedFileOnly)
                        .map(|store| store.with_lock_cancellation(lock_cancel))
                } else {
                    Ok(auto)
                }
            });
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(CliError::Engine(EngineError::Canceled)),
            res = secrets_fut => Ok(res.map_err(|e| {
                CliError::Engine(EngineError::Io(format!("secret store init panicked: {e}")))
            })??),
        }
    }
    .await;
    match result {
        Ok(secrets) => Ok((storage, secrets)),
        Err(err) => {
            let _ = storage.shutdown().await;
            Err(err)
        }
    }
}

/// Rehydrate the selected session and run the command's startup work.
async fn open_engine(
    app: AppConfig,
    preset: BootstrapPreset,
    cancel: &CancelToken,
) -> Result<BootstrappedEngine, CliError> {
    let (storage, secrets) = open_local_stores(&app, cancel).await?;
    let res: Result<BootstrappedEngine, CliError> = async {
        let mut cfg = EngineConfig::from_app_config(app)?;
        if !preset.probe_ntp() {
            cfg.app.ntp_server = None;
        }
        let (engine, backend) = EngineHandle::open_for_namespace(
            cfg,
            storage.clone(),
            secrets,
            OpenNamespaceOptions {
                require_auth: preset.require_auth(),
                fallback_without_ntp: false,
            },
            cancel,
        )
        .await?;

        let init = async {
            if preset.reconcile() {
                let _ = engine.reconcile_on_startup().await;
            }
            if preset == BootstrapPreset::Transfer {
                let _ = engine.backfill_profile().await;
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                backend.shutdown().await;
                return Err(CliError::Engine(EngineError::Canceled));
            }
            () = init => {}
        }

        let resolved_app = engine.config().app.clone();
        Ok(BootstrappedEngine {
            engine,
            backend,
            app: resolved_app,
        })
    }
    .await;
    if res.is_err() {
        let _ = storage.shutdown().await;
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detects(globals: &GlobalArgs, env: &[(&str, &str)], update: bool) -> bool {
        should_detect_system_proxy(
            globals,
            |k| {
                env.iter()
                    .find(|(key, _)| *key == k)
                    .map(|(_, v)| v.to_string())
            },
            update,
        )
        .expect("valid environment")
    }

    #[test]
    fn no_system_proxy_reads_like_every_other_boolean_variable() {
        let globals = GlobalArgs::default();
        for (value, detect) in [
            ("", true),
            ("0", true),
            ("false", true),
            ("off", true),
            ("no", true),
            ("1", false),
            ("true", false),
            ("ON", false),
        ] {
            assert_eq!(
                detects(&globals, &[("TDLN_NO_SYSTEM_PROXY", value)], false),
                detect,
                "TDLN_NO_SYSTEM_PROXY={value:?}"
            );
        }
        let err = should_detect_system_proxy(
            &globals,
            |k| (k == "TDLN_NO_SYSTEM_PROXY").then(|| "maybe".to_string()),
            false,
        )
        .expect_err("not a boolean");
        assert_eq!(err.exit_code(None), crate::exit_code::CliExit::Usage);
    }

    #[test]
    fn system_proxy_detection_skips_explicit_proxies_and_test_harnesses() {
        let none = GlobalArgs::default();
        assert!(detects(&none, &[], false));
        let direct = GlobalArgs {
            proxy: Some("direct".to_string()),
            ..GlobalArgs::default()
        };
        assert!(!detects(&direct, &[], false));
        assert!(!detects(
            &none,
            &[("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:1")],
            false
        ));
        assert!(!detects(&none, &[("TDLN_TEST_DC_PUBKEY", "pem")], false));
        // The update override only redirects `tdln update`; other commands keep the proxy.
        let update_base = [("TDLN_UPDATE_BASE_URL", "http://127.0.0.1:9")];
        assert!(!detects(&none, &update_base, true));
        assert!(detects(&none, &update_base, false));
    }
}
