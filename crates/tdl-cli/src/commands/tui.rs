use std::sync::Arc;

use tdl_core::AppConfig;
use tdl_tui::{TuiColorMode, TuiConfig, TuiError, TuiExit, TuiView, run_tui_with_engine};

use crate::cli::{TuiArgs, TuiColorArg, TuiViewArg};
use crate::config::{BootstrapMode, SIGNAL_SHUTDOWN_TIMEOUT, bootstrap_engine_with_reconcile};
use crate::exit_code::{CliError, CliExit, tui_exit_to_cli};

pub async fn run(args: TuiArgs, app: AppConfig) -> Result<CliExit, CliError> {
    let initial_view = match args.view {
        Some(TuiViewArg::Transfers) | None => TuiView::Transfers,
        Some(TuiViewArg::Queue) => TuiView::Queue,
        Some(TuiViewArg::History) => TuiView::History,
        Some(TuiViewArg::Chats) => TuiView::Chats,
        Some(TuiViewArg::Network) => TuiView::Network,
        Some(TuiViewArg::Accounts) => TuiView::Accounts,
    };

    let color_mode = match args.color {
        TuiColorArg::Auto => TuiColorMode::Auto,
        TuiColorArg::Mono => TuiColorMode::Mono,
        TuiColorArg::Ansi16 => TuiColorMode::Ansi16,
        TuiColorArg::Ansi256 => TuiColorMode::Ansi256,
        TuiColorArg::Truecolor => TuiColorMode::TrueColor,
    };

    let boot = bootstrap_engine_with_reconcile(
        app.clone(),
        BootstrapMode::AllowUnauthenticated,
        true,
        false,
    )
    .await?;
    let tui_cfg = TuiConfig {
        namespace: app.namespace,
        initial_view,
        color_mode,
        mouse_enabled: !args.no_mouse,
        ..TuiConfig::default()
    };

    let engine_arc = Arc::new(boot.engine);
    let cancel = engine_arc.cancel_token();
    let res = run_tui_with_engine(Arc::clone(&engine_arc), tui_cfg, cancel).await;

    if matches!(res, Ok(TuiExit::Interrupted { .. })) {
        let _ = tokio::time::timeout(SIGNAL_SHUTDOWN_TIMEOUT, async {
            if let Ok(engine_owned) = Arc::try_unwrap(engine_arc) {
                let _ = engine_owned.shutdown().await;
            }
            boot.backend.shutdown().await;
        })
        .await;
    } else {
        if let Ok(engine_owned) = Arc::try_unwrap(engine_arc) {
            let _ = engine_owned.shutdown().await;
        }
        boot.backend.shutdown().await;
    }

    match res {
        Ok(exit) => Ok(tui_exit_to_cli(exit)),
        Err(TuiError::NotATty) => Err(CliError::Tui(TuiError::NotATty)),
        Err(err) => Err(CliError::Tui(err)),
    }
}
