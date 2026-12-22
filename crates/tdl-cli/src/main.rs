#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> std::io::Result<ExitCode> {
    // Windows defaults to a 1 MiB main-thread stack; run the CLI future on a Tokio worker
    // with an 8 MiB stack matching Unix defaults so debug builds never hit stack overflow.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(8 * 1024 * 1024)
        .build()?;
    let args: Vec<OsString> = std::env::args_os().collect();
    tdl_cli::run_process(rt, args).map(tdl_cli::CliExit::into_exit_code)
}
