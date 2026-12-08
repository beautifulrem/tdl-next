use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use tdl_core::AppConfig;
use tdl_engine::{CancelToken, UpdateNotifier, update_check_disabled_by_env};
use tdl_tui::{TuiColorMode, TuiConfig, TuiExit, TuiView, ensure_tty, run_tui_with_backend};

use crate::cli::{TuiArgs, TuiColorArg, TuiViewArg};
use crate::commands::{interrupted_signal, spawn_cancel_watcher};
use crate::config::{BootstrapPreset, SIGNAL_SHUTDOWN_TIMEOUT, bootstrap};
use crate::exit_code::{CliError, CliExit, tui_exit_to_cli};
use crate::notice::current_channel_async;
use crate::output::OutputConfig;

async fn build_tui_config(args: TuiArgs, app: &AppConfig, output: OutputConfig) -> TuiConfig {
    let initial_view = match args.view {
        Some(TuiViewArg::Transfers) | None => TuiView::Transfers,
        Some(TuiViewArg::Queue) => TuiView::Queue,
        Some(TuiViewArg::History) => TuiView::History,
        Some(TuiViewArg::Chats) => TuiView::Chats,
        Some(TuiViewArg::Network) => TuiView::Network,
        Some(TuiViewArg::Accounts) => TuiView::Accounts,
    };
    let color_mode = match args.color {
        TuiColorArg::Auto if output.no_color || output.term_dumb => TuiColorMode::Mono,
        TuiColorArg::Auto => TuiColorMode::Auto,
        TuiColorArg::Color => TuiColorMode::Color,
        TuiColorArg::Mono => TuiColorMode::Mono,
    };
    // The TUI checks in-process: a session outlives the check, unlike a one-shot command.
    let update_notifier = if update_check_disabled_by_env(|key| std::env::var(key).ok()) {
        None
    } else {
        let channel = current_channel_async().await;
        Some(UpdateNotifier::new(
            crate::notice::app_for_update(app),
            env!("CARGO_PKG_VERSION"),
            channel,
        ))
        .filter(UpdateNotifier::applies)
    };

    TuiConfig {
        namespace: app.namespace.clone(),
        initial_view,
        color_mode,
        download_dir: args.dir,
        mouse_enabled: !args.no_mouse,
        animations: !args.no_animation,
        app_profile: Some(app.app_profile.clone()),
        update_notifier,
        ..TuiConfig::default()
    }
}

pub async fn run(
    args: TuiArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    // Validate interactive TTY upfront before opening SQLite, OS keychain, or MTProto sockets.
    ensure_tty()?;

    let tui_cfg = build_tui_config(args, &app, output).await;
    let configured_ntp = app.ntp_server.clone();
    let boot_cancel = CancelToken::new();
    // Keep the bootstrap signal watcher alive across the handoff into `run_tui_with_backend`
    // so no signal arriving between bootstrap and `EventSignals::os()` is swallowed after
    // `SIG_DFL` was replaced.
    let (local_sig, _boot_guard) = spawn_cancel_watcher(boot_cancel.clone(), sig_num);
    let boot = bootstrap(
        app.clone(),
        BootstrapPreset::Inspect,
        &boot_cancel,
        &local_sig,
    )
    .await?;

    if let Some(sig) = interrupted_signal(&local_sig) {
        let _ = boot.shutdown_bounded(SIGNAL_SHUTDOWN_TIMEOUT).await;
        return Err(CliError::Signal(sig));
    }

    let engine_arc = Arc::new(boot.engine);
    let backend_arc = boot.backend;
    // Child of `boot_cancel` (independent of `engine_arc`): engine `cancel_all` during
    // namespace switches must not end the TUI, while process signals cancel it cleanly.
    let cancel = boot_cancel.child_token();
    let res = run_tui_with_backend(
        Arc::clone(&engine_arc),
        Some(Arc::clone(&backend_arc)),
        configured_ntp,
        tui_cfg,
        cancel,
    )
    .await;

    let shutdown_fut = async {
        engine_arc.cancel_all();
        let storage = engine_arc.storage().clone();
        if let Ok(engine_owned) = Arc::try_unwrap(engine_arc) {
            let _ = engine_owned.shutdown().await;
        } else {
            let _ = storage.flush().await;
            let _ = storage.shutdown().await;
        }
        backend_arc.shutdown().await;
    };

    if matches!(res, Ok(TuiExit::Interrupted { .. })) || interrupted_signal(&local_sig).is_some() {
        let _ = tokio::time::timeout(SIGNAL_SHUTDOWN_TIMEOUT, shutdown_fut).await;
    } else {
        shutdown_fut.await;
    }

    match res {
        Ok(TuiExit::Clean) => {
            Ok(interrupted_signal(&local_sig).map_or(CliExit::Ok, CliExit::from_signal))
        }
        Ok(exit) => Ok(tui_exit_to_cli(exit)),
        Err(err) => Err(CliError::Tui(err)),
    }
}
