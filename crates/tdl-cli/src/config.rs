use std::sync::Arc;
use std::sync::atomic::AtomicI32;
use std::time::Duration;

use tdl_core::{
    AppConfig, AppProfile, CoreError, Namespace, ProxyConfig, StorageConfig, parse_env_bool,
    parse_go_duration,
};
use tdl_engine::{CancelToken, EngineConfig, EngineError, EngineHandle, OpenNamespaceOptions};
use tdl_protocol::GrammersBackend;
use tdl_storage::{SecretStore, SecretStoreUse, StorageHandle, StorageOptions};

use crate::cancel::cancel_error;
use crate::cli::GlobalArgs;
use crate::exit_code::CliError;

/// What a command needs from engine startup in [`bootstrap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootstrapPreset {
    /// Transfers and chat queries: fails fast with `AuthError` when the namespace has no
    /// stored session, measures the configured NTP offset, and reconciles interrupted transfers.
    Transfer,
    /// Interactive login can create credentials and reconciles interrupted transfers.
    Login,
    /// The TUI supports login but leaves interrupted transfers alone at startup.
    #[cfg(feature = "tui")]
    Tui,
    /// Logout and backups: works without a session (the backend connects lazily and
    /// sends no RPC on its own), skips NTP, and reconciles interrupted transfers.
    Session,
    /// Diagnostics (`doctor`): works without a session, skips NTP,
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
        matches!(self, Self::Transfer | Self::Session | Self::Login)
    }

    fn secret_store_use(self) -> SecretStoreUse {
        match self {
            Self::Login => SecretStoreUse::Login,
            #[cfg(feature = "tui")]
            Self::Tui => SecretStoreUse::Login,
            _ => SecretStoreUse::Existing,
        }
    }
}

/// The variables that limit what `tdln` may do.
const LIMITS: [&str; 3] = ["TDLN_READ_ONLY", "TDLN_ALLOWED_CHATS", "TDLN_ALLOWED_DIRS"];

/// Reads a variable. A value that is not Unicode counts as unset, but not for a limit:
/// that is read with U+FFFD in place of the bytes, so it is an error and not turned off.
pub(crate) fn env_value(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotUnicode(raw)) if LIMITS.contains(&name) => {
            Some(raw.to_string_lossy().into_owned())
        }
        Err(_) => None,
    }
}

/// Builds a validated [`AppConfig`] with precedence: `CLI > TDLN_* env > defaults`, then
/// adopts the system proxy when none was asked for.
///
/// `globals` already holds each flag or, when it is absent, its `TDLN_*` variable (clap
/// reads both); the environment supplies only the variables that have no flag. `update`
/// says the command is `tdln update`, the only one `TDLN_UPDATE_BASE_URL` redirects.
pub(crate) async fn build_app_config(
    globals: &GlobalArgs,
    update: bool,
) -> Result<AppConfig, CliError> {
    let get_env = env_value;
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

// Skip blank settings without trimming meaningful whitespace in e.g. a template.
fn nonblank(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.trim().is_empty())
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
    let non_empty = |key: &str| nonblank(get_env(key).as_deref()).is_some();
    let opted_out = match nonblank(get_env("TDLN_NO_SYSTEM_PROXY").as_deref()) {
        Some(v) => parse_env_bool(v, "TDLN_NO_SYSTEM_PROXY")?,
        None => false,
    };
    let explicit_proxy = nonblank(globals.proxy.as_deref()).is_some();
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

    app.app_profile = custom_profile(get_env)?.unwrap_or(app.app_profile);

    if let Some(ref ns) = globals.ns {
        app.namespace = Namespace::new(ns.trim())?;
    }
    if let Some(storage) = nonblank(globals.storage.as_deref()) {
        app.storage = StorageConfig::parse(storage)?;
    }
    if let Some(proxy) = nonblank(globals.proxy.as_deref()) {
        // A bad URL is a configuration error, exactly as when it comes from TDLN_PROXY.
        app.proxy = ProxyConfig::from_url(proxy).map_err(CoreError::from)?;
    }
    if let Some(ntp) = globals.ntp.as_deref().map(str::trim) {
        app.ntp_server = (!ntp.is_empty()).then(|| ntp.to_owned());
    }
    if let Some(timeout) = nonblank(globals.reconnect_timeout.as_deref()) {
        let dur = parse_go_duration(timeout)?;
        app.reconnect_timeout = (!dur.is_zero()).then_some(dur);
    }
    if let Some(delay) = nonblank(globals.delay.as_deref()) {
        app.delay = parse_go_duration(delay)?;
    }
    if let Some(tpl) = nonblank(globals.template.as_deref()) {
        tpl.clone_into(&mut app.dl_template);
    }
    app.threads = globals.threads.unwrap_or(app.threads);
    app.limit = globals.limit.unwrap_or(app.limit);
    app.pool_size = globals.pool.unwrap_or(app.pool_size);
    app.part_size = globals.size.unwrap_or(app.part_size);
    app.debug |= globals.debug || globals.verbose;
    app.disable_progress_ps |= globals.disable_progress_ps;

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

fn custom_profile(
    get_env: impl Fn(&str) -> Option<String>,
) -> Result<Option<AppProfile>, CliError> {
    let id = get_env("TDLN_API_ID").unwrap_or_default();
    let hash = get_env("TDLN_API_HASH").unwrap_or_default();
    let (raw, hash) = (id.trim(), hash.trim());
    if raw.is_empty() {
        if hash.is_empty() {
            return Ok(None);
        }
        return Err(CliError::Usage(
            "TDLN_API_ID must be set and non-empty when TDLN_API_HASH is set".to_string(),
        ));
    }
    let api_id: i32 = raw
        .parse()
        .map_err(|e| CliError::Usage(format!("invalid TDLN_API_ID '{raw}': {e}")))?;
    if api_id <= 0 {
        return Err(CliError::Usage(format!(
            "invalid TDLN_API_ID '{raw}': must be > 0"
        )));
    }
    if hash.is_empty() {
        return Err(CliError::Usage(
            "TDLN_API_HASH must be set and non-empty when TDLN_API_ID is set".to_string(),
        ));
    }
    Ok(Some(AppProfile::custom(api_id, hash)?))
}

/// Maximum time spent flushing storage and closing backend connections when exiting on `SIGINT`/`SIGTERM`.
pub(crate) const SIGNAL_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

/// Active bootstrapped engine and backend handles for clean shutdown.
#[derive(Debug)]
pub(crate) struct BootstrappedEngine {
    pub engine: EngineHandle,
    pub backend: Arc<GrammersBackend>,
    pub app: AppConfig,
}

impl BootstrappedEngine {
    pub(crate) async fn shutdown(self) -> Result<(), CliError> {
        let Self {
            engine, backend, ..
        } = self;
        let res = engine.shutdown().await;
        backend.shutdown().await;
        res?;
        Ok(())
    }

    #[cfg(feature = "tui")]
    pub(crate) async fn shutdown_bounded(self, timeout: Duration) {
        match tokio::time::timeout(timeout, self.shutdown()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::debug!(%error, "TUI shutdown failed after signal"),
            Err(_) => tracing::debug!("TUI shutdown timed out after signal"),
        }
    }
}

/// Opens the engine for a command as `preset` describes. `cancel` stops startup
/// and credential lock waits. Commands also pass it to individual operations.
pub(crate) async fn bootstrap(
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

/// Open the local stores using saved backend references without loading session credentials.
pub(crate) async fn open_local_stores(
    app: &AppConfig,
    cancel: &CancelToken,
    usage: SecretStoreUse,
) -> Result<(StorageHandle, SecretStore), CliError> {
    let storage = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(CliError::Engine(EngineError::Canceled)),
        res = StorageHandle::open_with_lock_cancellation(
            StorageOptions::in_data_dir(&app.data_dir), cancel.clone()
        ) => res?,
    };
    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(CliError::Engine(EngineError::Canceled)),
        res = storage.open_secret_store(&app.namespace, usage) => res.map_err(CliError::from),
    };
    match result {
        Ok(secrets) => Ok((storage, secrets.with_lock_cancellation(cancel.clone()))),
        Err(err) => {
            if let Err(error) = storage.shutdown().await {
                tracing::warn!(%error, "failed to close storage after opening the secret store failed");
            }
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
    let (storage, secrets) = open_local_stores(&app, cancel, preset.secret_store_use()).await?;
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
            if preset.reconcile()
                && let Err(error) = engine.reconcile_on_startup().await
            {
                tracing::warn!(%error, "startup reconciliation was incomplete");
            }
            if preset == BootstrapPreset::Transfer
                && let Err(error) = engine.backfill_profile().await
            {
                tracing::debug!(%error, "optional profile refresh failed");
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
    if res.is_err()
        && let Err(error) = storage.shutdown().await
    {
        tracing::warn!(%error, "failed to close storage after engine startup failed");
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
