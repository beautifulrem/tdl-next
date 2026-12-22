#![forbid(unsafe_code)]

//! TDL Next modern CLI, inline progress UI (`F27`), and fullscreen TUI launcher (`F28`).

mod cancel;
pub mod cli;
mod commands;
mod config;
mod connecting;
mod exit_code;
mod logging;
mod notice;
mod output;
mod progress;
mod prompt;
mod style;
mod system_proxy;
mod term;

pub use commands::chat::parse_export_type;
pub use commands::completion::generate_completion_bytes;
pub use config::build_app_config_with;
#[cfg(feature = "tui")]
pub use exit_code::tui_exit_to_cli;
pub use exit_code::{CliError, CliExit};
pub use output::OutputConfig;
pub use progress::{
    InlineArea, InlineBuffer, InlineProgressState, InlineRenderOptions, clamp_inline_area,
    format_buffer_lines, render_inline_to_buffer,
};

use std::ffi::OsString;
use std::io::{self, ErrorKind, Write};
use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use clap::error::ErrorKind as ClapErrorKind;
use clap::{ColorChoice, CommandFactory};

use crate::cli::Cli;

fn args_before_separator(args: &[OsString]) -> impl Iterator<Item = &OsString> {
    args.iter()
        .skip(1)
        .take_while(|arg| arg.as_os_str() != "--")
}

/// Returns `true` if `"--no-color"` appears in `args` before `"--"`.
pub fn has_cli_no_color_flag(args: &[OsString]) -> bool {
    args_before_separator(args).any(|arg| arg == "--no-color")
}

/// Run the command on a dedicated multithreaded runtime, leaving the main
/// thread available to bound a final diagnostic if a writer cannot start.
pub fn run_process(rt: tokio::runtime::Runtime, args: Vec<OsString>) -> io::Result<CliExit> {
    let (fallback, interrupted) = tokio::sync::oneshot::channel();
    let command = rt.spawn(run_args(args, Some(fallback)));
    let (result, pending) = rt.block_on(async {
        tokio::select! {
            result = command => (result, false),
            Ok(code) = interrupted => (Ok(code), true),
        }
    });
    if pending {
        rt.shutdown_timeout(config::SIGNAL_SHUTDOWN_TIMEOUT);
    }
    match result {
        Ok(code) => Ok(code),
        Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
        Err(err) => Err(io::Error::other(err)),
    }
}

/// Parses `args` and executes the CLI asynchronously, returning a deterministic [`CliExit`].
///
/// After a signal, if the OS cannot start the diagnostic thread, this embedded
/// entry point returns the exit status without emitting the text or `--json-errors`
/// record. Use [`run_process`] for the CLI's bounded fallback. Always check the
/// status because a closed or blocked stderr can still prevent delivery.
pub async fn run_cli_args<I, T>(args: I) -> CliExit
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    run_args(args.into_iter().map(Into::into).collect(), None).await
}

async fn run_args(
    raw_args: Vec<OsString>,
    fallback: Option<tokio::sync::oneshot::Sender<CliExit>>,
) -> CliExit {
    if raw_args.len() <= 1
        && std::env::var_os(notice::CHECK_CHILD_ENV).as_deref() == Some(std::ffi::OsStr::new("1"))
    {
        notice::run_check_child().await;
        return CliExit::Ok;
    }
    system_proxy::clear();
    // `--json-errors` must be honored even when argument parsing fails, so detect it on the
    // raw argv (before a `--` boundary) rather than on the parsed globals.
    let parse_json_errors = args_before_separator(&raw_args)
        .any(|arg| arg == "--json-errors" || arg == "--progress-jsonl");
    let cli_no_color = has_cli_no_color_flag(&raw_args);
    let out_cfg = OutputConfig::detect(false, false, cli_no_color);
    let mut cli = match styled_command(&out_cfg)
        .try_get_matches_from(raw_args)
        .and_then(|mut matches| <Cli as clap::FromArgMatches>::from_arg_matches_mut(&mut matches))
    {
        Ok(c) => c,
        Err(err) => return handle_clap_error(&err, &out_cfg, parse_json_errors),
    };
    // --progress-jsonl implies --json-errors and defaults stdout to --jsonl receipts.
    if cli.command.progress_jsonl() {
        cli.global.json_errors = true;
        cli.global.jsonl = !cli.global.json;
    }

    // Keep only the credential-free endpoint for connection error hints.
    let proxy_endpoint = cli
        .global
        .proxy
        .as_deref()
        .and_then(system_proxy::redact_endpoint);
    let json_errors = cli.global.json_errors
        || (matches!(&cli.command, cli::Commands::External(_)) && parse_json_errors);
    let failure = match &cli.command {
        cli::Commands::Download(_) => ("batch_failed", "One or more downloads failed"),
        cli::Commands::Doctor(_) => ("unhealthy", "One or more diagnostic checks failed"),
        cli::Commands::Extension(_) => ("blocked", "Extension execution blocked"),
        _ => ("general", "Command failed"),
    };
    let sig_num = Arc::new(AtomicI32::new(0));
    let mut notice = None;
    let code = match Box::pin(commands::dispatch(cli, Arc::clone(&sig_num), &mut notice)).await {
        Ok(code) => {
            if json_errors && code != CliExit::Ok {
                let (err_code, msg) = match code {
                    CliExit::SigHup | CliExit::SigInt | CliExit::SigTerm => {
                        ("signal", "interrupted by signal")
                    }
                    _ => failure,
                };
                code.report_json(err_code, msg, None);
            }
            code
        }
        Err(err) => {
            report_failure(
                err,
                cancel::interrupted_signal(&sig_num),
                json_errors,
                out_cfg,
                proxy_endpoint,
                fallback,
            )
            .await
        }
    };
    // After the result and any `error:` line, so the notice never splits them.
    // A shutdown error can take precedence over a signal in the exit code.
    if let Some(notice) = notice
        && cancel::interrupted_signal(&sig_num).is_none()
    {
        notice.finish(code).await;
    }
    code
}

fn styled_command(out_cfg: &OutputConfig) -> clap::Command {
    let color_choice = if out_cfg.no_color || out_cfg.term_dumb {
        ColorChoice::Never
    } else {
        ColorChoice::Auto
    };

    // Help goes to stdout for `--help` and to stderr when a subcommand is missing; only color
    // the pre-rendered wordmark when both streams allow ANSI, so pipes never see stray escapes.
    let help_paint = style::Paint::new(out_cfg.color_stdout() && out_cfg.color_stderr());
    let wordmark = format!(
        "{} {}",
        help_paint.word(tdl_core::brand::WORDMARK),
        help_paint.ink(
            &format!(
                "{} · v{}",
                tdl_core::brand::LABEL,
                env!("CARGO_PKG_VERSION")
            ),
            style::Ink::Dim
        )
    );
    Cli::command()
        .color(color_choice)
        .styles(help_styles())
        .before_help(wordmark)
}

async fn report_failure(
    err: CliError,
    sig: Option<i32>,
    json_errors: bool,
    out_cfg: OutputConfig,
    proxy_endpoint: Option<String>,
    fallback: Option<tokio::sync::oneshot::Sender<CliExit>>,
) -> CliExit {
    let err = match (err, sig) {
        (CliError::Engine(tdl_engine::EngineError::Canceled), Some(s)) => CliError::Signal(s),
        (other, _) => other,
    };
    let code = err.exit_code(sig);
    if err.is_silent() {
        return code;
    }
    let report = move || {
        if sig.is_some() && out_cfg.stderr_is_tty {
            connecting::retire();
            progress::finish_frame();
        }
        if json_errors {
            code.report_json(err.machine_code(code), &err.to_string(), err.engine_error());
        } else {
            let mut stderr = io::stderr().lock();
            let detected = system_proxy::active();
            let hint = if err.is_connection_failure() {
                connecting::connection_hint(proxy_endpoint.as_deref(), detected.as_ref())
            } else {
                String::new()
            };
            let paint = style::Paint::stderr(&out_cfg);
            let msg = tdl_core::text::sanitize_single_line(&err.to_string());
            let _ = writeln!(
                stderr,
                "{} {msg}{}",
                paint.ink("error:", style::Ink::Err),
                paint.ink(&hint, style::Ink::Dim)
            );
            let _ = stderr.flush();
        }
    };
    if sig.is_some() {
        let report = Arc::new(report);
        let writer = Arc::clone(&report);
        match (cancel::spawn_writer(move || writer()), fallback) {
            (Ok(rx), _) => {
                let _ = tokio::time::timeout(config::SIGNAL_SHUTDOWN_TIMEOUT, rx).await;
            }
            (Err(_), Some(fallback)) => {
                // The main thread now owns the deadline. No new worker is needed.
                let _ = fallback.send(code);
                report();
            }
            // An embedded caller has no shutdown guard. Trying to spawn
            // another worker here can panic under the same resource limit.
            (Err(_), None) => return code,
        }
    } else {
        report();
    }
    code
}

/// Help colors in the TUI's vocabulary: bold headings, bold accent for commands and flags
/// (as the TUI shows keys), dim placeholders, and a bold red error label.
fn help_styles() -> clap::builder::Styles {
    use clap::builder::styling::{AnsiColor, Effects, Style};
    let key = Style::new()
        .fg_color(Some(AnsiColor::Cyan.into()))
        .effects(Effects::BOLD);
    clap::builder::Styles::styled()
        .header(Style::new().effects(Effects::BOLD))
        .usage(Style::new().effects(Effects::BOLD))
        .literal(key)
        .placeholder(Style::new().effects(Effects::DIMMED))
        .valid(Style::new().fg_color(Some(AnsiColor::Green.into())))
        .invalid(Style::new().fg_color(Some(AnsiColor::Yellow.into())))
        .error(
            Style::new()
                .fg_color(Some(AnsiColor::Red.into()))
                .effects(Effects::BOLD),
        )
}

fn handle_clap_error(err: &clap::Error, out_cfg: &OutputConfig, json_errors: bool) -> CliExit {
    let render = |color: bool| {
        let styled = err.render();
        if color && style::vt_supported() {
            styled.ansi().to_string()
        } else {
            styled.to_string()
        }
    };
    match err.kind() {
        ClapErrorKind::DisplayHelp | ClapErrorKind::DisplayVersion => {
            let rendered = render(out_cfg.color_stdout());
            let mut stdout = io::stdout().lock();
            match stdout
                .write_all(rendered.as_bytes())
                .and_then(|()| stdout.flush())
            {
                Ok(()) => CliExit::Ok,
                Err(io_err) if io_err.kind() == ErrorKind::BrokenPipe => CliExit::Ok,
                Err(io_err) => {
                    if json_errors {
                        CliExit::Storage.report_json("storage", &io_err.to_string(), None);
                    } else {
                        let _ = writeln!(io::stderr(), "error: {io_err}");
                    }
                    CliExit::Storage
                }
            }
        }
        // A clap render echoes the offending argv back; under --json-errors emit a fixed
        // message instead so a secret passed as a flag value can never leak.
        _ if json_errors => {
            CliExit::Usage.report_json("usage", "Invalid arguments; see --help for usage", None);
            CliExit::Usage
        }
        _ => {
            let rendered = render(out_cfg.color_stderr());
            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(rendered.as_bytes());
            let _ = stderr.flush();
            CliExit::Usage
        }
    }
}
