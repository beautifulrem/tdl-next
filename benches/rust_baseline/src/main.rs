#![forbid(unsafe_code)]

mod bench_backend;
mod parity_scenarios;
mod r5_resilience_tui;
mod r5_transfer;
mod sanity;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let mut is_sanity = false;
    let mut scenario: Option<String> = None;
    let mut iters: usize = 1;

    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--sanity" => is_sanity = true,
            "--scenario" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("missing value for --scenario");
                    return ExitCode::from(2);
                }
                scenario = Some(args[i].clone());
            }
            "--iters" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("missing value for --iters");
                    return ExitCode::from(2);
                }
                match args[i].parse::<usize>() {
                    Ok(v) if v >= 1 => iters = v,
                    _ => {
                        eprintln!("invalid --iters value: {}", args[i]);
                        return ExitCode::from(2);
                    }
                }
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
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

    let res = rt.block_on(async {
        if let Some(out) = parity_scenarios::run_parity_scenario(&scen, iters).await? {
            return Ok::<_, Box<dyn std::error::Error>>(Some(out));
        }
        if let Some(out) = r5_transfer::run_r5_transfer_scenario(&scen, iters).await? {
            return Ok(Some(out));
        }
        r5_resilience_tui::run_r5_resilience_tui_scenario(&scen, iters).await
    });

    match res {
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

#[cfg(test)]
mod tests {
    #[test]
    fn bench_error_types_fit_within_clippy_result_large_err_budget() {
        assert!(std::mem::size_of::<tdl_protocol::ProtocolError>() <= 128);
        assert!(std::mem::size_of::<Box<dyn std::error::Error>>() <= 128);
    }
}
