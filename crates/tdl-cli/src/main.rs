#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    // Windows defaults to a 1 MiB main-thread stack; run the CLI future on a Tokio worker
    // with an 8 MiB stack matching Unix defaults so debug builds never hit stack overflow.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(8 * 1024 * 1024)
        .build()
        .expect("failed to build Tokio runtime");
    let args: Vec<OsString> = std::env::args_os().collect();
    let code = rt.block_on(async move {
        match tokio::spawn(tdl_cli::run_cli_args(args)).await {
            Ok(code) => code,
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            Err(err) => panic!("CLI task canceled unexpectedly: {err}"),
        }
    });
    code.into_exit_code()
}
