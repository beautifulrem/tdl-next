pub mod auth;
pub mod backup;
pub mod chat;
pub mod completion;
pub mod dl;
pub mod doctor;
pub mod extension;
pub mod forward;
#[cfg(feature = "tui")]
pub mod tui;
pub mod up;
pub mod update;
pub mod version;

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use tdl_core::AppConfig;
use tdl_engine::{CancelToken, EngineError, EngineHandle};

use crate::cli::{Cli, Commands};
use crate::config::{
    BootstrapMode, BootstrappedEngine, SIGNAL_SHUTDOWN_TIMEOUT, bootstrap_engine_cancellable,
    build_app_config, storage_path_warning,
};
use crate::connecting::ConnectIndicator;
use crate::exit_code::{CliError, CliExit};
use crate::logging::init_logging;
use crate::output::{OutputConfig, write_stderr_line};
use crate::progress::{InlineProgressTask, InlineRenderOptions};
use crate::style::{Ink, Paint};

/// Spawns OS signal listeners (`SIGHUP`, `SIGINT`, `SIGTERM`) that cooperatively cancel `cancel`
/// and record the received signal number (`1`, `2`, or `15`) into `sig_num`.
///
/// Signal handlers are registered synchronously before returning so signals arriving
/// immediately after (e.g. right after an interactive prompt prints) are never lost.
pub fn spawn_cancel_watcher(cancel: CancelToken, sig_num: Arc<AtomicI32>) -> Arc<AtomicI32> {
    let sig_out = Arc::clone(&sig_num);

    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let sigint = signal(SignalKind::interrupt()).ok();
        let sigterm = signal(SignalKind::terminate()).ok();
        let sighup = signal(SignalKind::hangup()).ok();
        if let (Some(mut sigint), Some(mut sigterm), Some(mut sighup)) = (sigint, sigterm, sighup) {
            tokio::spawn(async move {
                tokio::select! {
                    _ = sigint.recv() => {
                        let _ = sig_out.compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire);
                        cancel.cancel();
                    }
                    _ = sigterm.recv() => {
                        let _ = sig_out.compare_exchange(0, 15, Ordering::AcqRel, Ordering::Acquire);
                        cancel.cancel();
                    }
                    _ = sighup.recv() => {
                        let _ = sig_out.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
                        cancel.cancel();
                    }
                    _ = cancel.cancelled() => {}
                }
            });
        }
    }

    #[cfg(not(unix))]
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                let _ = sig_out.compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire);
                cancel.cancel();
            }
            _ = cancel.cancelled() => {}
        }
    });

    sig_num
}

pub fn interrupted_signal(sig_num: &AtomicI32) -> Option<i32> {
    let v = sig_num.load(Ordering::Acquire);
    (v != 0).then_some(v)
}

/// Races an engine future against cooperative OS signal cancellation (`SIGINT`/`SIGTERM`),
/// dropping stalled network awaits immediately instead of hanging until TCP/HTTP timeouts.
pub async fn run_cancellable<F, T>(
    cancel: &CancelToken,
    sig_num: &AtomicI32,
    fut: F,
) -> Result<T, CliError>
where
    F: Future<Output = Result<T, EngineError>>,
{
    tokio::select! {
        biased;
        () = cancel.cancelled() => {
            if let Some(sig) = interrupted_signal(sig_num) {
                Err(CliError::Signal(sig))
            } else {
                Err(CliError::Engine(EngineError::Canceled))
            }
        }
        res = fut => match res {
            Ok(val) => Ok(val),
            Err(EngineError::Canceled) => {
                if let Some(sig) = interrupted_signal(sig_num) {
                    Err(CliError::Signal(sig))
                } else {
                    Err(CliError::Engine(EngineError::Canceled))
                }
            }
            Err(err) => Err(CliError::Engine(err)),
        }
    }
}

/// Shuts down the bootstrapped engine cleanly on normal exits or boundedly when interrupted by a signal.
pub async fn shutdown_after_run<T>(
    boot: BootstrappedEngine,
    local_sig: &AtomicI32,
    res: Result<T, CliError>,
) -> Result<T, CliError> {
    if let Some(sig) = interrupted_signal(local_sig) {
        let _ = boot.shutdown_bounded(SIGNAL_SHUTDOWN_TIMEOUT).await;
        return match res {
            Err(CliError::Signal(s)) => Err(CliError::Signal(s)),
            Err(CliError::Engine(EngineError::Canceled)) | Ok(_) => Err(CliError::Signal(sig)),
            Err(other) => Err(other),
        };
    }
    let shutdown_res = boot.shutdown().await;
    let val = res?;
    shutdown_res?;
    Ok(val)
}

/// Bootstraps an authenticated engine with signal cancellation and inline stderr progress,
/// runs `op`, flushes progress, and shuts down cleanly.
pub async fn run_with_inline_progress<F, Fut, T>(
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
    op: F,
) -> Result<T, CliError>
where
    F: FnOnce(EngineHandle, AppConfig, CancelToken) -> Fut,
    Fut: Future<Output = Result<T, EngineError>>,
{
    let cancel = CancelToken::new();
    let local_sig = spawn_cancel_watcher(cancel.clone(), sig_num);
    let boot =
        bootstrap_engine_cancellable(app, BootstrapMode::RequireAuth, false, &cancel, &local_sig)
            .await?;

    let progress = InlineProgressTask::spawn(
        boot.engine.clone(),
        output,
        InlineRenderOptions {
            color: output.color_stderr(),
            debug: boot.app.debug,
            disable_progress_ps: boot.app.disable_progress_ps,
        },
    );

    let res = run_cancellable(
        &cancel,
        &local_sig,
        op(boot.engine.clone(), boot.app.clone(), cancel.clone()),
    )
    .await;
    progress.finish().await;
    shutdown_after_run(boot, &local_sig, res).await
}

/// Top-level async dispatcher for parsed `Cli` commands.
pub async fn dispatch(cli: Cli, sig_num: Arc<AtomicI32>) -> Result<CliExit, CliError> {
    let output = OutputConfig::detect(cli.global.json, cli.global.jsonl, cli.global.no_color);
    let debug = cli.global.debug || cli.global.verbose;

    match cli.command {
        Commands::Version(args) => {
            version::run(args, output)?;
            Ok(CliExit::Ok)
        }
        Commands::Completion(args) => {
            completion::run(args)?;
            Ok(CliExit::Ok)
        }
        Commands::Extension(args) => {
            let app = build_app_config(&cli.global, false)?;
            extension::run(args, &app, output)
        }
        Commands::External(ext_args) => {
            let app = build_app_config(&cli.global, false)?;
            Err(extension::handle_external_subcommand(&ext_args, &app))
        }
        other => {
            let app = build_app_config(&cli.global, matches!(other, Commands::Update(_)))?;
            if let Some(warning) = storage_path_warning(&app) {
                let paint = Paint::stderr(&output);
                write_stderr_line(&format!("{} {warning}", paint.ink("warning:", Ink::Warn)))?;
            }
            #[cfg(feature = "tui")]
            let suppress_tty_logs = matches!(other, Commands::Tui(_))
                && std::io::IsTerminal::is_terminal(&std::io::stderr());
            #[cfg(not(feature = "tui"))]
            let suppress_tty_logs = false;
            if !suppress_tty_logs {
                init_logging(app.debug || debug, output.color_stderr());
            }

            #[cfg(feature = "tui")]
            let fullscreen = matches!(other, Commands::Tui(_));
            #[cfg(not(feature = "tui"))]
            let fullscreen = false;
            let indicator = (!(fullscreen || app.debug || debug)).then(|| {
                ConnectIndicator::spawn(
                    &output,
                    crate::connecting::route_label(
                        cli.global.proxy.as_deref(),
                        crate::system_proxy::active(),
                    ),
                )
            });

            let res = match other {
                Commands::Login(args) => auth::run_login(args, app, output, sig_num).await,
                Commands::Account(args) => auth::run_account(args, app, output, sig_num).await,
                Commands::Logout(args) => auth::run_logout(args, app, output, sig_num).await,
                Commands::Download(args) => dl::run(args, app, output, sig_num).await,
                Commands::Upload(args) => up::run(args, app, output, sig_num).await,
                Commands::Forward(args) => forward::run(args, app, output, sig_num).await,
                Commands::Chat(args) => chat::run(args, app, output, sig_num).await,
                Commands::Backup(args) => backup::run_backup(args, app, output, sig_num).await,
                Commands::Recover(args) => backup::run_recover(args, app, output, sig_num).await,
                Commands::Update(args) => update::run(args, app, output, sig_num).await,
                Commands::Doctor(args) => doctor::run(args, app, output, sig_num).await,
                #[cfg(feature = "tui")]
                Commands::Tui(args) => tui::run(args, app, output, sig_num).await,
                Commands::Version(_)
                | Commands::Completion(_)
                | Commands::Extension(_)
                | Commands::External(_) => unreachable!(),
            };
            if let Some(indicator) = indicator {
                indicator.finish().await;
            }
            res
        }
    }
}
