use std::io;

use tracing_subscriber::EnvFilter;

/// Initializes `tracing` logging strictly on `stderr` without exposing secrets.
///
/// In normal mode (`debug == false`), `tracing` output is suppressed on terminal streams
/// so raw RPC names, `DEBUG`, and `TRACE` tokens never leak into normal CLI or progress output.
/// When `debug == true` (via `--debug`, `--verbose`, or `TDLN_DEBUG=1`), diagnostic logs are
/// emitted to `stderr` at `debug` level, with ANSI color codes only when `color` is set
/// (the caller passes the stderr color decision, so a piped stderr stays plain text).
pub(crate) fn init_logging(debug: bool, color: bool) {
    if !debug {
        return;
    }

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("tdl_cli=debug,tdl_engine=debug,tdl_protocol=debug,tdl_serve=debug,warn")
    });

    let _ = tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(filter)
        .with_ansi(color)
        .with_target(true)
        .try_init();
}
