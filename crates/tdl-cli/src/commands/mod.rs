mod auth;
mod backup;
mod capabilities;
pub(crate) mod chat;
pub(crate) mod completion;
mod dl;
mod doctor;
mod extension;
mod forward;
#[cfg(feature = "tui")]
mod tui;
mod up;
pub(crate) mod update;
mod version;

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use tdl_core::AppConfig;
use tdl_engine::{CancelToken, EngineError, EngineHandle};

use crate::cancel::{OnCancel, finish_command, spawn_cancel_watcher};
use crate::cli::{AccountArgs, AccountCommands, Cli, Commands};
use crate::config::{
    BootstrapPreset, bootstrap, build_app_config, build_app_config_with, storage_path_warning,
};
use crate::connecting::ConnectIndicator;
use crate::exit_code::{CliError, CliExit};
use crate::logging::init_logging;
use crate::notice::NoticeRun;
use crate::output::{OutputConfig, write_stderr_line};
use crate::progress::{InlineProgressTask, InlineRenderOptions};
use crate::style::{Ink, Paint};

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
    finish_command(boot.shutdown(), &cancel, &local_sig, res).await
}

/// Bootstraps an engine with signal cancellation, runs a cancellable engine op, and shuts down cleanly.
pub(crate) async fn run_bootstrapped<F, Fut, T>(
    on_cancel: OnCancel,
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
            on_cancel
                .run(&cancel, &sig, op(engine, boot_app, cancel.clone()))
                .await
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
pub(crate) async fn run_with_inline_progress<F, Fut, T>(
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
            let res = OnCancel::Drain
                .run(&cancel, &sig, op(engine, boot_app, cancel.clone()))
                .await;
            progress.finish().await;
            res
        },
    )
    .await
}

/// Runs a transfer and reports its summary. A checked run that stops early returns its error
/// next to the summary, so that the receipt is printed before the command fails.
pub(crate) async fn run_transfer<F, Fut, T>(
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
    progress_jsonl: bool,
    checked: bool,
    op: F,
    report: impl FnOnce(T, bool) -> Result<CliExit, CliError>,
) -> Result<CliExit, CliError>
where
    F: FnOnce(EngineHandle, CancelToken) -> Fut,
    Fut: Future<Output = Result<(T, Option<EngineError>), EngineError>>,
{
    // A signal replaces the result of the session, so keep the summary outside it.
    let mut finished = None;
    let slot = &mut finished;
    let status = run_with_inline_progress(
        app,
        output,
        sig_num,
        progress_jsonl,
        |engine, _, cancel| async move {
            *slot = Some(op(engine, cancel).await?);
            Ok(())
        },
    )
    .await;
    match finished {
        Some((summary, error)) if checked => {
            // A signal after the last item leaves a complete receipt.
            let failed = matches!(&status, Err(err) if !matches!(err, CliError::Signal(_)));
            let printed = report(summary, failed || error.is_some());
            if let Some(err) = error.filter(|err| !err.is_canceled() || status.is_ok()) {
                return Err(err.into());
            }
            status.and(printed)
        }
        Some((summary, _)) => status.and_then(|()| report(summary, false)),
        None => Err(status
            .err()
            .unwrap_or_else(|| CliError::General("the transfer ended without a summary".into()))),
    }
}

/// Top-level async dispatcher for parsed `Cli` commands. A command that may end with an
/// update notice leaves it in `notice`, for the caller to show once the result is printed.
pub(crate) async fn dispatch(
    cli: Cli,
    sig_num: Arc<AtomicI32>,
    notice: &mut Option<NoticeRun>,
) -> Result<CliExit, CliError> {
    let output = OutputConfig::detect(cli.global.json, cli.global.jsonl, cli.global.no_color);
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
            let indicator = prepare_output(&other, &app, &output, cli.global.proxy.as_deref())?;

            let res = run_configured(other, app, output, sig_num).await;
            if let Some(indicator) = indicator {
                indicator.finish().await;
            }
            res
        }
    }
}

async fn run_configured(
    command: Commands,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    match command {
        Commands::Login(args) => Box::pin(auth::run_login(args, app, output, sig_num)).await,
        Commands::Account(args) => Box::pin(auth::run_account(args, app, output, sig_num)).await,
        Commands::Logout(args) => Box::pin(auth::run_logout(args, app, output, sig_num)).await,
        Commands::Download(args) => Box::pin(dl::run(args, app, output, sig_num)).await,
        Commands::Upload(args) => Box::pin(up::run(args, app, output, sig_num)).await,
        Commands::Forward(args) => Box::pin(forward::run(args, app, output, sig_num)).await,
        Commands::Chat(args) => Box::pin(chat::run(args, app, output, sig_num)).await,
        Commands::Backup(args) => Box::pin(backup::run_backup(args, app, output, sig_num)).await,
        Commands::Recover(args) => Box::pin(backup::run_recover(args, app, output, sig_num)).await,
        Commands::Update(args) => Box::pin(update::run(args, app, output, sig_num)).await,
        Commands::Doctor(args) => Box::pin(doctor::run(args, app, output, sig_num)).await,
        #[cfg(feature = "tui")]
        Commands::Tui(args) => Box::pin(tui::run(args, app, output, sig_num)).await,
        Commands::Version(_)
        | Commands::Completion(_)
        | Commands::Capabilities { .. }
        | Commands::Extension(_)
        | Commands::External(_) => unreachable!(),
    }
}

fn write_warning(
    output: &OutputConfig,
    progress_jsonl: bool,
    warning: &str,
) -> Result<(), CliError> {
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
        let paint = Paint::stderr(output);
        write_stderr_line(&format!("{} {warning}", paint.ink("warning:", Ink::Warn)))?;
    }
    Ok(())
}

fn prepare_output(
    other: &Commands,
    app: &AppConfig,
    output: &OutputConfig,
    proxy: Option<&str>,
) -> Result<Option<ConnectIndicator>, CliError> {
    let progress_jsonl = other.progress_jsonl();
    if let Some(warning) = storage_path_warning(app) {
        write_warning(output, progress_jsonl, &warning)?;
    }
    #[cfg(feature = "tui")]
    let fullscreen = matches!(other, Commands::Tui(_));
    #[cfg(not(feature = "tui"))]
    let fullscreen = false;
    // Log lines would tear the fullscreen UI when it shares the terminal with stderr,
    // and would corrupt the JSONL progress stream.
    if !progress_jsonl && !(fullscreen && std::io::IsTerminal::is_terminal(&std::io::stderr())) {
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
    Ok(
        (!(fullscreen || app.debug || skips_telegram_connect || progress_jsonl)).then(|| {
            ConnectIndicator::spawn(
                output,
                crate::connecting::route_label(proxy, detected.as_ref()),
            )
        }),
    )
}
