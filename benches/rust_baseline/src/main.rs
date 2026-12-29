#![forbid(unsafe_code)]

mod bench_backend;
mod parity_scenarios;
mod r5_resilience_tui;
mod r5_transfer;
mod sanity;

use std::process::ExitCode;

async fn run_scenario(
    name: &str,
    iters: usize,
) -> Result<Option<parity_scenarios::BenchOutput>, Box<dyn std::error::Error>> {
    if let Some(out) = parity_scenarios::run_parity_scenario(name, iters).await? {
        return Ok(Some(out));
    }
    if let Some(out) = r5_transfer::run_r5_transfer_scenario(name, iters).await? {
        return Ok(Some(out));
    }
    r5_resilience_tui::run_r5_resilience_tui_scenario(name, iters).await
}

fn main() -> std::io::Result<ExitCode> {
    // Reopening a database should exercise the same reader as tdln, even
    // on a minimal benchmark host without a system interpreter.
    #[cfg(unix)]
    if tdl_storage::init_preflight_reader()? {
        return Ok(ExitCode::SUCCESS);
    }
    Ok(run())
}

fn run() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut is_sanity = false;
    let mut scenario: Option<String> = None;
    let mut iters: usize = 1;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--sanity" => is_sanity = true,
            "--scenario" | "--iters" => {
                let Some(value) = args.next() else {
                    eprintln!("missing value for {arg}");
                    return ExitCode::from(2);
                };
                if arg == "--scenario" {
                    scenario = Some(value);
                } else if let Ok(n) = value.parse::<std::num::NonZeroUsize>() {
                    iters = n.get();
                } else {
                    eprintln!("invalid --iters value: {value}");
                    return ExitCode::from(2);
                }
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("failed to build tokio runtime: {err}");
            return ExitCode::from(1);
        }
    };

    if is_sanity {
        return match rt.block_on(sanity::run_sanity()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("SANITY FAILED: {err}");
                ExitCode::from(1)
            }
        };
    }

    let Some(scen) = scenario else {
        eprintln!("usage: tdl-bench --sanity | --scenario <ID> [--iters <N>]");
        return ExitCode::from(2);
    };

    match rt.block_on(run_scenario(&scen, iters)) {
        Ok(Some(out)) => match serde_json::to_string(&out) {
            Ok(line) => {
                println!("{line}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("json encode error: {err}");
                ExitCode::from(1)
            }
        },
        Ok(None) => {
            eprintln!("unknown scenario: {scen}");
            ExitCode::from(2)
        }
        Err(err) => {
            eprintln!("scenario {scen} failed: {err}");
            ExitCode::from(1)
        }
    }
}
