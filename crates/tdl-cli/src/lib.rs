#![forbid(unsafe_code)]

//! TDL Next modern CLI, inline progress UI (`F27`), and fullscreen TUI launcher (`F28`).

pub mod cli;
pub mod commands;
pub mod config;
pub mod exit_code;
pub mod logging;
pub mod output;
pub mod progress;
pub mod prompt;
pub mod style;

use std::ffi::OsString;
use std::io::{self, ErrorKind, Write};
use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use clap::error::ErrorKind as ClapErrorKind;
use clap::{ColorChoice, CommandFactory, Parser};

use crate::cli::Cli;
use crate::exit_code::{CliError, CliExit};
use crate::output::OutputConfig;

/// Returns `true` if `"--no-color"` appears in `args` before `"--"`.
pub fn has_cli_no_color_flag(args: &[OsString]) -> bool {
    args.iter()
        .skip(1)
        .take_while(|arg| arg.as_os_str() != "--")
        .any(|arg| arg.as_os_str() == "--no-color")
}

/// Parses `args` and executes the CLI asynchronously, returning a deterministic [`CliExit`].
pub async fn run_cli_args<I, T>(args: I) -> CliExit
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let raw_args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let cli_no_color = has_cli_no_color_flag(&raw_args);
    let out_cfg = OutputConfig::detect(false, false, cli_no_color);
    let color_choice = if out_cfg.no_color || out_cfg.term_dumb {
        ColorChoice::Never
    } else {
        ColorChoice::Auto
    };

    let cmd = Cli::command().color(color_choice);
    let matches = match cmd.try_get_matches_from(raw_args) {
        Ok(m) => m,
        Err(err) => return handle_clap_error(err),
    };
    let cli = match <Cli as clap::FromArgMatches>::from_arg_matches(&matches) {
        Ok(c) => c,
        Err(err) => return handle_clap_error(err),
    };

    let proxy_hint = cli.global.proxy.as_deref().and_then(proxy_endpoint_hint);
    let sig_num = Arc::new(AtomicI32::new(0));
    match commands::dispatch(cli, Arc::clone(&sig_num)).await {
        Ok(code) => code,
        Err(err) => {
            let sig = commands::interrupted_signal(&sig_num);
            let err = match (err, sig) {
                (CliError::Engine(tdl_engine::EngineError::Canceled), Some(s)) => {
                    CliError::Signal(s)
                }
                (other, _) => other,
            };
            let code = err.exit_code(sig);
            if !err.is_silent() {
                let mut stderr = io::stderr().lock();
                let hint = match (err.is_connection_failure(), proxy_hint) {
                    (true, Some(endpoint)) => format!(" (via proxy {endpoint})"),
                    (true, None) => {
                        " (direct connection; set --proxy or TDLN_PROXY if this network needs one)"
                            .to_string()
                    }
                    _ => String::new(),
                };
                let paint = style::Paint::stderr(&out_cfg);
                let _ = writeln!(
                    stderr,
                    "{} {err}{}",
                    paint.ink("error:", style::Ink::Err),
                    paint.ink(&hint, style::Ink::Dim)
                );
                let _ = stderr.flush();
            }
            code
        }
    }
}

/// Formats the configured proxy as `scheme://host:port` (never credentials),
/// or `None` when unset, empty, direct, or unparsable.
fn proxy_endpoint_hint(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    let (scheme, host, port) = match tdl_protocol::ProxyConfig::from_url(raw).ok()? {
        tdl_protocol::ProxyConfig::Direct => return None,
        tdl_protocol::ProxyConfig::Socks5 {
            host,
            port,
            remote_dns,
            ..
        } => (if remote_dns { "socks5h" } else { "socks5" }, host, port),
        tdl_protocol::ProxyConfig::HttpConnect {
            host, port, tls, ..
        } => (if tls { "https" } else { "http" }, host, port),
    };
    Some(if host.contains(':') {
        format!("{scheme}://[{host}]:{port}")
    } else {
        format!("{scheme}://{host}:{port}")
    })
}

fn handle_clap_error(err: clap::Error) -> CliExit {
    match err.kind() {
        ClapErrorKind::DisplayHelp | ClapErrorKind::DisplayVersion => {
            let rendered = err.render().to_string();
            let mut stdout = io::stdout().lock();
            match stdout
                .write_all(rendered.as_bytes())
                .and_then(|()| stdout.flush())
            {
                Ok(()) => CliExit::Ok,
                Err(io_err) if io_err.kind() == ErrorKind::BrokenPipe => CliExit::Ok,
                Err(io_err) => {
                    let _ = writeln!(io::stderr(), "error: {io_err}");
                    CliExit::Storage
                }
            }
        }
        _ => {
            let rendered = err.render().to_string();
            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(rendered.as_bytes());
            let _ = stderr.flush();
            CliExit::Usage
        }
    }
}

/// Ensures `Cli` parse error conversion is available for tests.
pub fn parse_cli_from<I, T>(args: I) -> Result<Cli, CliError>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    Cli::try_parse_from(args).map_err(|e| CliError::Usage(e.to_string()))
}
