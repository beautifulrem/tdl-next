pub mod auth;
pub mod backup;
mod capabilities;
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

use crate::cli::{AccountArgs, AccountCommands, Cli, Commands};
use crate::config::{
    BootstrapPreset, BootstrappedEngine, SIGNAL_SHUTDOWN_TIMEOUT, bootstrap, build_app_config,
    build_app_config_with, storage_path_warning,
};
use crate::connecting::ConnectIndicator;
use crate::exit_code::{CliError, CliExit};
use crate::logging::init_logging;
use crate::notice::NoticeRun;
use crate::output::{OutputConfig, write_stderr_line};
use crate::progress::{InlineProgressTask, InlineRenderOptions};
use crate::style::{Ink, Paint};

/// RAII guard that cancels a signal watcher token on drop so signal tasks never leak.
pub(crate) struct CancelGuard(CancelToken);

impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Spawns OS signal listeners (`SIGHUP`, `SIGINT`, `SIGTERM`) that cooperatively cancel `cancel`
/// and record the received signal number (`1`, `2`, or `15`) into `sig_num`.
///
/// Signal handlers are registered synchronously before returning so signals arriving
/// immediately after (e.g. right after an interactive prompt prints) are never lost.
pub(crate) fn spawn_cancel_watcher(
    cancel: CancelToken,
    sig_num: Arc<AtomicI32>,
) -> (Arc<AtomicI32>, CancelGuard) {
    let guard = CancelGuard(cancel.clone());
    let sig_out = Arc::clone(&sig_num);

    #[cfg(unix)]
    {
        use tokio::signal::unix::{Signal, SignalKind, signal};
        async fn recv_signal(sig: Option<&mut Signal>) {
            match sig {
                Some(sig) => {
                    sig.recv().await;
                }
                None => std::future::pending().await,
            }
        }
        let mut sigint = signal(SignalKind::interrupt()).ok();
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sighup = signal(SignalKind::hangup()).ok();
        if sigint.is_some() || sigterm.is_some() || sighup.is_some() {
            tokio::spawn(async move {
                let sig = tokio::select! {
                    () = recv_signal(sigint.as_mut()) => Some(2),
                    () = recv_signal(sigterm.as_mut()) => Some(15),
                    () = recv_signal(sighup.as_mut()) => Some(1),
                    () = cancel.cancelled() => None,
                };
                if let Some(code) = sig {
                    let _ = sig_out.compare_exchange(0, code, Ordering::AcqRel, Ordering::Acquire);
                    cancel.cancel();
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

    (sig_num, guard)
}

pub fn interrupted_signal(sig_num: &AtomicI32) -> Option<i32> {
    let v = sig_num.load(Ordering::Acquire);
    (v != 0).then_some(v)
}

/// The error for work stopped by its cancel token: the signal that fired it, if any.
pub fn cancel_error(sig_num: &AtomicI32) -> CliError {
    match interrupted_signal(sig_num) {
        Some(sig) => CliError::Signal(sig),
        None => CliError::Engine(EngineError::Canceled),
    }
}

/// Runs a `CancelToken`-aware engine future, giving it up to [`SIGNAL_SHUTDOWN_TIMEOUT`] to
/// unwind cooperatively (persist `Paused`/`Canceled`, close disk writers, clean staging dirs)
/// after `cancel` fires before dropping it.
pub async fn run_cancellable_graceful<F, T>(
    cancel: &CancelToken,
    sig_num: &AtomicI32,
    fut: F,
) -> Result<T, CliError>
where
    F: Future<Output = Result<T, EngineError>>,
{
    let mut fut = std::pin::pin!(fut);
    tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let _ = tokio::time::timeout(SIGNAL_SHUTDOWN_TIMEOUT, fut.as_mut()).await;
            Err(cancel_error(sig_num))
        }
        res = fut.as_mut() => res.map_err(|err| match err {
            EngineError::Canceled => cancel_error(sig_num),
            err => CliError::Engine(err),
        }),
    }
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
        () = cancel.cancelled() => Err(cancel_error(sig_num)),
        res = fut => res.map_err(|err| match err {
            EngineError::Canceled => cancel_error(sig_num),
            err => CliError::Engine(err),
        }),
    }
}

/// Shuts down the bootstrapped engine cleanly on normal exits or boundedly when interrupted by a signal.
pub async fn shutdown_after_run<T>(
    boot: BootstrappedEngine,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
    res: Result<T, CliError>,
) -> Result<T, CliError> {
    finish_command(boot.shutdown(), cancel, local_sig, res).await
}

async fn finish_command<T>(
    shutdown: impl Future<Output = Result<(), CliError>>,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
    res: Result<T, CliError>,
) -> Result<T, CliError> {
    // Keep polling the same shutdown future if the signal arrives during
    // teardown. A completed future must never be polled a second time.
    let mut shutdown = std::pin::pin!(shutdown);
    let shutdown_res = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            if interrupted_signal(local_sig).is_some() {
                let _ = tokio::time::timeout(SIGNAL_SHUTDOWN_TIMEOUT, shutdown).await;
                Ok(())
            } else {
                shutdown.await
            }
        }
        result = shutdown.as_mut() => result,
    };
    if let Some(sig) = interrupted_signal(local_sig) {
        return match res {
            Err(CliError::Signal(s)) => Err(CliError::Signal(s)),
            Err(CliError::Engine(EngineError::Canceled)) | Ok(_) => Err(CliError::Signal(sig)),
            Err(other) => Err(other),
        };
    }
    let val = res?;
    shutdown_res?;
    Ok(val)
}

/// Bootstraps an engine with signal cancellation, runs `op`, and shuts down cleanly.
pub(crate) async fn run_session<F, Fut, T>(
    app: AppConfig,
    preset: BootstrapPreset,
    sig_num: Arc<AtomicI32>,
    op: F,
) -> Result<T, CliError>
where
    F: FnOnce(EngineHandle, AppConfig, CancelToken, Arc<AtomicI32>) -> Fut,
    Fut: Future<Output = Result<T, CliError>>,
{
    let cancel = CancelToken::new();
    let (local_sig, _guard) = spawn_cancel_watcher(cancel.clone(), sig_num);
    let boot = bootstrap(app, preset, &cancel, &local_sig).await?;
    let res = op(
        boot.engine.clone(),
        boot.app.clone(),
        cancel.clone(),
        Arc::clone(&local_sig),
    )
    .await;
    shutdown_after_run(boot, &cancel, &local_sig, res).await
}

/// Bootstraps an engine with signal cancellation, runs a cancellable engine op, and shuts down cleanly.
pub(crate) async fn run_bootstrapped<F, Fut, T>(
    app: AppConfig,
    preset: BootstrapPreset,
    sig_num: Arc<AtomicI32>,
    op: F,
) -> Result<T, CliError>
where
    F: FnOnce(EngineHandle, AppConfig, CancelToken) -> Fut,
    Fut: Future<Output = Result<T, EngineError>>,
{
    run_session(
        app,
        preset,
        sig_num,
        |engine, boot_app, cancel, sig| async move {
            run_cancellable(&cancel, &sig, op(engine, boot_app, cancel.clone())).await
        },
    )
    .await
}

/// Bootstraps an engine with signal cancellation, runs a `CancelToken`-aware engine op with a
/// bounded cooperative teardown window on signals, and shuts down cleanly.
pub(crate) async fn run_bootstrapped_graceful<F, Fut, T>(
    app: AppConfig,
    preset: BootstrapPreset,
    sig_num: Arc<AtomicI32>,
    op: F,
) -> Result<T, CliError>
where
    F: FnOnce(EngineHandle, AppConfig, CancelToken) -> Fut,
    Fut: Future<Output = Result<T, EngineError>>,
{
    run_session(
        app,
        preset,
        sig_num,
        |engine, boot_app, cancel, sig| async move {
            run_cancellable_graceful(&cancel, &sig, op(engine, boot_app, cancel.clone())).await
        },
    )
    .await
}

/// Emits pre-formatted table/JSON/JSONL output to stdout, adding a trailing newline if absent.
pub(crate) fn write_rendered_output(rendered: &str) -> Result<(), CliError> {
    if rendered.is_empty() {
        return Ok(());
    }
    if rendered.ends_with('\n') {
        crate::output::write_stdout_bytes(rendered.as_bytes())
    } else {
        crate::output::write_stdout_line(rendered)
    }
}

/// Bootstraps an authenticated engine with signal cancellation and inline stderr progress,
/// runs `op`, flushes progress, and shuts down cleanly.
pub async fn run_with_inline_progress<F, Fut, T>(
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
    progress_jsonl: bool,
    op: F,
) -> Result<T, CliError>
where
    F: FnOnce(EngineHandle, AppConfig, CancelToken) -> Fut,
    Fut: Future<Output = Result<T, EngineError>>,
{
    run_session(
        app,
        BootstrapPreset::Transfer,
        sig_num,
        |engine, boot_app, cancel, sig| async move {
            let progress = InlineProgressTask::spawn(
                engine.clone(),
                output,
                InlineRenderOptions {
                    color: output.color_stderr(),
                    debug: boot_app.debug,
                    disable_progress_ps: boot_app.disable_progress_ps,
                },
                progress_jsonl,
            );
            let res =
                run_cancellable_graceful(&cancel, &sig, op(engine, boot_app, cancel.clone())).await;
            progress.finish().await;
            res
        },
    )
    .await
}

/// Top-level async dispatcher for parsed `Cli` commands. A command that may end with an
/// update notice leaves it in `notice`, for the caller to show once the result is printed.
pub async fn dispatch(
    cli: Cli,
    sig_num: Arc<AtomicI32>,
    notice: &mut Option<NoticeRun>,
) -> Result<CliExit, CliError> {
    let output = OutputConfig::detect(cli.global.json, cli.global.jsonl, cli.global.no_color);
    let progress_jsonl = cli.command.progress_jsonl();
    // Local-only commands never talk to Telegram or GitHub, so skip system proxy detection.
    let local_app = || build_app_config_with(&cli.global, |k| std::env::var(k).ok());

    match cli.command {
        Commands::Version(args) => {
            version::run(args, output).await?;
            Ok(CliExit::Ok)
        }
        Commands::Completion(args) => {
            completion::run(args)?;
            Ok(CliExit::Ok)
        }
        Commands::Capabilities { path } => {
            capabilities::run(output, &path)?;
            Ok(CliExit::Ok)
        }
        Commands::Extension(args) => extension::run(args, &local_app()?, output).await,
        Commands::External(ext_args) => {
            Err(extension::handle_external_subcommand(&ext_args, &local_app()?).await)
        }
        Commands::Update(args) if args.notify.is_some() => {
            update::run(args, local_app()?, output, sig_num).await
        }
        other => {
            let app = build_app_config(&cli.global, matches!(other, Commands::Update(_))).await?;
            // A structured error must be the last stderr line when --json-errors is set.
            *notice = if cli.global.json_errors {
                None
            } else {
                NoticeRun::start(&other, &output, &app).await
            };
            if let Some(warning) = storage_path_warning(&app) {
                if progress_jsonl {
                    write_stderr_line(
                        &serde_json::json!({
                            "schema_version": 1,
                            "type": "warning",
                            "message": warning,
                        })
                        .to_string(),
                    )?;
                } else {
                    let paint = Paint::stderr(&output);
                    write_stderr_line(&format!("{} {warning}", paint.ink("warning:", Ink::Warn)))?;
                }
            }
            #[cfg(feature = "tui")]
            let fullscreen = matches!(other, Commands::Tui(_));
            #[cfg(not(feature = "tui"))]
            let fullscreen = false;
            // Log lines would tear the fullscreen UI when it shares the terminal with stderr,
            // and would corrupt the JSONL progress stream.
            if !progress_jsonl
                && !(fullscreen && std::io::IsTerminal::is_terminal(&std::io::stderr()))
            {
                init_logging(app.debug, output.color_stderr());
            }
            let detected = crate::system_proxy::active();
            let skips_telegram_connect = matches!(
                other,
                Commands::Backup(_)
                    | Commands::Recover(_)
                    | Commands::Update(_)
                    | Commands::Account(AccountArgs {
                        command: AccountCommands::Ls(_)
                    })
            );
            let indicator =
                (!(fullscreen || app.debug || skips_telegram_connect || progress_jsonl)).then(
                    || {
                        ConnectIndicator::spawn(
                            &output,
                            crate::connecting::route_label(
                                cli.global.proxy.as_deref(),
                                detected.as_ref(),
                            ),
                        )
                    },
                );

            let res = match other {
                Commands::Login(args) => {
                    Box::pin(auth::run_login(args, app, output, sig_num)).await
                }
                Commands::Account(args) => {
                    Box::pin(auth::run_account(args, app, output, sig_num)).await
                }
                Commands::Logout(args) => {
                    Box::pin(auth::run_logout(args, app, output, sig_num)).await
                }
                Commands::Download(args) => Box::pin(dl::run(args, app, output, sig_num)).await,
                Commands::Upload(args) => Box::pin(up::run(args, app, output, sig_num)).await,
                Commands::Forward(args) => Box::pin(forward::run(args, app, output, sig_num)).await,
                Commands::Chat(args) => Box::pin(chat::run(args, app, output, sig_num)).await,
                Commands::Backup(args) => {
                    Box::pin(backup::run_backup(args, app, output, sig_num)).await
                }
                Commands::Recover(args) => {
                    Box::pin(backup::run_recover(args, app, output, sig_num)).await
                }
                Commands::Update(args) => Box::pin(update::run(args, app, output, sig_num)).await,
                Commands::Doctor(args) => Box::pin(doctor::run(args, app, output, sig_num)).await,
                #[cfg(feature = "tui")]
                Commands::Tui(args) => Box::pin(tui::run(args, app, output, sig_num)).await,
                Commands::Version(_)
                | Commands::Completion(_)
                | Commands::Capabilities { .. }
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use super::*;

    #[tokio::test]
    async fn finish_command_observes_signals_during_the_final_poll() {
        for signal in [1, 2, 15] {
            let sig = AtomicI32::new(0);
            let close = async {
                sig.store(signal, Ordering::Release);
                Ok(())
            };
            let result = finish_command(close, &CancelToken::new(), &sig, Ok(())).await;
            assert!(matches!(result, Err(CliError::Signal(s)) if s == signal));
        }
    }

    #[tokio::test]
    async fn finish_command_bounds_shutdown_when_a_signal_arrives_late() {
        let sig = AtomicI32::new(0);
        let cancel = CancelToken::new();
        let close = async {
            sig.store(15, Ordering::Release);
            cancel.cancel();
            std::future::pending().await
        };
        let result = tokio::time::timeout(
            SIGNAL_SHUTDOWN_TIMEOUT + Duration::from_secs(1),
            finish_command(close, &cancel, &sig, Ok(())),
        )
        .await
        .expect("shutdown did not stop");
        assert!(matches!(result, Err(CliError::Signal(15))));
    }

    #[tokio::test]
    async fn finish_command_continues_shutdown_without_hiding_a_command_error() {
        let sig = AtomicI32::new(0);
        let cancel = CancelToken::new();
        let mut drained = false;
        let close = async {
            sig.store(2, Ordering::Release);
            cancel.cancel();
            tokio::task::yield_now().await;
            drained = true;
            Ok(())
        };
        let result = finish_command::<()>(
            close,
            &cancel,
            &sig,
            Err(CliError::Usage("invalid input".into())),
        )
        .await;
        assert!(matches!(result, Err(CliError::Usage(_))));
        assert!(drained);
    }

    #[tokio::test]
    async fn run_cancellable_graceful_waits_for_cooperative_teardown_on_signal() {
        let cancel = CancelToken::new();
        let sig_num = AtomicI32::new(0);
        let teardown_completed = Arc::new(AtomicBool::new(false));
        let done_flag = Arc::clone(&teardown_completed);
        let cancel_inner = cancel.clone();
        let cancel_trigger = cancel.clone();

        let fut = async move {
            cancel_inner.cancelled().await;
            tokio::time::sleep(Duration::from_millis(40)).await;
            done_flag.store(true, Ordering::Release);
            Err::<(), EngineError>(EngineError::Canceled)
        };

        let trigger = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            sig_num.store(2, Ordering::Release);
            cancel_trigger.cancel();
        };

        let (res, ()) = tokio::join!(run_cancellable_graceful(&cancel, &sig_num, fut), trigger);
        assert!(matches!(res, Err(CliError::Signal(2))));
        assert!(
            teardown_completed.load(Ordering::Acquire),
            "cooperative teardown inside fut must finish before run_cancellable_graceful drops it"
        );
    }

    #[tokio::test]
    async fn run_cancellable_graceful_bounds_hung_future_by_signal_timeout() {
        let cancel = CancelToken::new();
        let sig_num = AtomicI32::new(15);
        cancel.cancel();

        let started = Instant::now();
        let res = run_cancellable_graceful(
            &cancel,
            &sig_num,
            std::future::pending::<Result<(), EngineError>>(),
        )
        .await;
        assert!(matches!(res, Err(CliError::Signal(15))));
        assert!(
            started.elapsed() < SIGNAL_SHUTDOWN_TIMEOUT + Duration::from_secs(1),
            "hung future must be dropped once SIGNAL_SHUTDOWN_TIMEOUT elapses"
        );
    }
}
