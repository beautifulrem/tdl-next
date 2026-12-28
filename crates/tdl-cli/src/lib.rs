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

/// Parses `args` and executes the CLI asynchronously, returning a deterministic [`CliExit`].
pub async fn run_cli_args<I, T>(args: I) -> CliExit
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let raw_args: Vec<OsString> = args.into_iter().map(Into::into).collect();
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
    let verbose_errors = cli.global.debug || cli.global.verbose;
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
                code.report_json(err_code, msg, None, None, None);
            }
            code
        }
        Err(err) => report_failure(
            err,
            cancel::interrupted_signal(&sig_num),
            json_errors,
            verbose_errors,
            &out_cfg,
            proxy_endpoint.as_deref(),
        ),
    };
    // After the result and any `error:` line, so the notice never splits them.
    if let Some(notice) = notice {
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

fn report_failure(
    err: CliError,
    sig: Option<i32>,
    json_errors: bool,
    verbose_errors: bool,
    out_cfg: &OutputConfig,
    proxy_endpoint: Option<&str>,
) -> CliExit {
    let err = match (err, sig) {
        (CliError::Engine(tdl_engine::EngineError::Canceled), Some(s)) => CliError::Signal(s),
        (other, _) => other,
    };
    let code = err.exit_code(sig);
    if !err.is_silent() {
        let diag = err.diagnostic();
        let detail = diag.as_ref().and_then(|d| d.verbose_detail(verbose_errors));
        if json_errors {
            let message = diag
                .as_ref()
                .map_or_else(|| err.to_string(), |d| d.summary.clone());
            let hint = diag.as_ref().and_then(|d| d.hint.as_deref());
            code.report_json(
                err.machine_code(code),
                &message,
                err.engine_error(),
                hint,
                detail,
            );
        } else {
            let connection_failure = err.is_connection_failure();
            let conn_hint = if connection_failure {
                let detected = system_proxy::active();
                connecting::connection_hint(proxy_endpoint, detected.as_ref())
            } else {
                String::new()
            };
            let paint = style::Paint::stderr(out_cfg);
            let raw_summary = diag
                .as_ref()
                .map_or_else(|| err.to_string(), |d| d.summary.clone());
            let msg = tdl_core::text::sanitize_single_line(&raw_summary);
            let _ = output::write_stderr_line(&format!(
                "{} {msg}{}",
                paint.ink("error:", style::Ink::Err),
                paint.ink(&conn_hint, style::Ink::Dim)
            ));
            if !connection_failure
                && let Some(hint) = diag
                    .as_ref()
                    .and_then(|d| d.hint.as_deref())
                    .map(tdl_core::text::sanitize_single_line)
                    .filter(|h| !h.is_empty())
            {
                let _ = output::write_stderr_line(&format!(
                    "{} {}",
                    paint.ink("hint:", style::Ink::Dim),
                    paint.ink(&hint, style::Ink::Dim)
                ));
            }
            if let Some(detail) = detail.map(tdl_core::text::sanitize_single_line) {
                let _ = output::write_stderr_line(&format!(
                    "{} {}",
                    paint.ink("detail:", style::Ink::Dim),
                    paint.ink(&detail, style::Ink::Dim)
                ));
            }
        }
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

/// What to change after a parse error. It is built from the names that `tdln` defines and
/// never from the rejected input, which can hold a secret.
fn usage_hint(err: &clap::Error) -> Option<String> {
    use clap::error::{ContextKind, ContextValue};
    let names = |kind| match err.get(kind) {
        Some(ContextValue::String(name)) => Some(name.clone()),
        Some(ContextValue::Strings(names)) if !names.is_empty() => Some(names.join(", ")),
        _ => None,
    };
    // For the kinds below, clap fills `InvalidArg` and `PriorArg` from argument definitions.
    let arg = || names(ContextKind::InvalidArg);
    match err.kind() {
        ClapErrorKind::UnknownArgument => names(ContextKind::SuggestedArg)
            .map(|similar| format!("unknown argument; a similar one is {similar}")),
        ClapErrorKind::InvalidSubcommand => names(ContextKind::SuggestedSubcommand)
            .map(|similar| format!("unknown command; a similar one is {similar}")),
        ClapErrorKind::MissingSubcommand => {
            names(ContextKind::ValidSubcommand).map(|valid| format!("add a subcommand: {valid}"))
        }
        ClapErrorKind::MissingRequiredArgument => {
            arg().map(|missing| format!("add the required {missing}"))
        }
        ClapErrorKind::ArgumentConflict => {
            let arg = arg()?;
            Some(match names(ContextKind::PriorArg) {
                Some(other) if other != arg => format!("{arg} cannot be used with {other}"),
                _ => format!("{arg} cannot be used here, or only once"),
            })
        }
        ClapErrorKind::InvalidValue => {
            let arg = arg()?;
            Some(match names(ContextKind::ValidValue) {
                Some(valid) => format!("the value of {arg} must be one of: {valid}"),
                None => format!("{arg} needs a value"),
            })
        }
        ClapErrorKind::ValueValidation => {
            arg().map(|arg| format!("the value of {arg} is not valid"))
        }
        ClapErrorKind::TooManyValues
        | ClapErrorKind::TooFewValues
        | ClapErrorKind::WrongNumberOfValues => {
            arg().map(|arg| format!("{arg} has the wrong number of values"))
        }
        _ => None,
    }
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
                        CliExit::Storage.report_json(
                            "storage",
                            &io_err.to_string(),
                            None,
                            None,
                            None,
                        );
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
            let hint = usage_hint(err);
            let record = CliExit::Usage.error_record(
                "usage",
                "Invalid arguments; see --help for usage",
                None,
                hint.as_deref(),
                None,
            );
            let _ = crate::output::write_stderr_line(&record.to_string());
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
