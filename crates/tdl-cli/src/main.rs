#![forbid(unsafe_code)]

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let code = tdl_cli::run_cli_args(std::env::args_os()).await;
    code.into_exit_code()
}
