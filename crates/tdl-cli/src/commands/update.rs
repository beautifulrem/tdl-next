use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use tdl_core::AppConfig;
use tdl_engine::{CancelToken, UpdateOptions};

use crate::cli::UpdateArgs;
use crate::commands::{run_cancellable, shutdown_after_run, spawn_cancel_watcher};
use crate::config::bootstrap_ephemeral_engine_cancellable;
use crate::exit_code::{CliError, CliExit};
use crate::output::{
    OutputConfig, write_stdout_json_pretty, write_stdout_jsonl_item, write_stdout_line,
};
use crate::prompt::prompt_confirm_cancellable;
use crate::style::{Outcome, Paint};

pub async fn run(
    args: UpdateArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let cancel = CancelToken::new();
    let local_sig = spawn_cancel_watcher(cancel.clone(), sig_num);
    let boot = bootstrap_ephemeral_engine_cancellable(app, &cancel, &local_sig).await?;

    let mut opts = UpdateOptions {
        target_version: args.version,
        force: args.force,
        current_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        ..UpdateOptions::default()
    };

    let res: Result<CliExit, CliError> = async {
        if args.dry_run {
            let check =
                run_cancellable(&cancel, &local_sig, boot.engine.check_update(opts, &cancel))
                    .await?;
            if output.json {
                write_stdout_json_pretty(&check)?;
            } else if output.jsonl {
                write_stdout_jsonl_item(&check)?;
            } else {
                let paint = Paint::stdout(&output);
                let headline = if check.update_available {
                    format!(
                        "Update available: {} -> {}",
                        check.current_version, check.latest_version
                    )
                } else {
                    format!("Up to date at {}", check.current_version)
                };
                let outcome = if check.update_available {
                    Outcome::Partial
                } else {
                    Outcome::Ok
                };
                write_stdout_line(&paint.receipt(outcome, &headline, &[]))?;
                write_stdout_line(&paint.fields(&format!(
                    "Current: {}\nLatest: {}\nAsset: {}",
                    check.current_version, check.latest_version, check.asset_name
                )))?;
            }
            Ok(CliExit::Ok)
        } else {
            let proceed = if args.yes {
                true
            } else {
                let check = run_cancellable(
                    &cancel,
                    &local_sig,
                    boot.engine.check_update(opts.clone(), &cancel),
                )
                .await?;
                if !check.update_available && !args.force {
                    if output.json {
                        write_stdout_json_pretty(&check)?;
                    } else if output.jsonl {
                        write_stdout_jsonl_item(&check)?;
                    } else {
                        write_stdout_line(&Paint::stdout(&output).receipt(
                            Outcome::Ok,
                            &format!("Already up to date at {}", check.current_version),
                            &[format!("latest {}", check.latest_version)],
                        ))?;
                    }
                    false
                } else {
                    let confirmed = prompt_confirm_cancellable(
                        &format!(
                            "Update tdln {} -> {}? [y/N]: ",
                            check.current_version, check.latest_version
                        ),
                        &cancel,
                        &local_sig,
                    )
                    .await?;
                    if confirmed {
                        // Pin exact confirmed tag to avoid TOCTOU release drift and `/releases` fallback.
                        opts.target_version = Some(check.latest_version);
                    }
                    confirmed
                }
            };

            if !proceed {
                Ok(CliExit::Ok)
            } else {
                let apply =
                    run_cancellable(&cancel, &local_sig, boot.engine.apply_update(opts, &cancel))
                        .await?;
                if output.json {
                    write_stdout_json_pretty(&apply)?;
                } else if output.jsonl {
                    write_stdout_jsonl_item(&apply)?;
                } else if apply.updated {
                    write_stdout_line(&Paint::stdout(&output).receipt(
                        Outcome::Ok,
                        &format!(
                            "Updated {} to {}",
                            apply.binary_path.display(),
                            apply.check.latest_version
                        ),
                        &[format!("sha256 {}", apply.sha256_hex)],
                    ))?;
                } else {
                    write_stdout_line(&format!(
                        "Already up to date ({})",
                        apply.check.current_version
                    ))?;
                }
                Ok(CliExit::Ok)
            }
        }
    }
    .await;

    shutdown_after_run(boot, &local_sig, res).await
}
