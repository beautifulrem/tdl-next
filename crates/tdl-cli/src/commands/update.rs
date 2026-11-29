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
                write_stdout_line(&format!(
                    "Current: {} | Latest: {} | Update available: {} | Asset: {}",
                    check.current_version,
                    check.latest_version,
                    check.update_available,
                    check.asset_name
                ))?;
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
                        write_stdout_line(&format!(
                            "Already up to date (current={}, latest={})",
                            check.current_version, check.latest_version
                        ))?;
                    }
                    false
                } else {
                    let confirmed = prompt_confirm_cancellable(
                        &format!(
                            "Update tdln {} -> {}? [y/N]: ",
                            check.current_version, check.latest_version
                        ),
                        false,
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
                    write_stdout_line(&format!(
                        "Updated {} to {} (sha256={})",
                        apply.binary_path.display(),
                        apply.check.latest_version,
                        apply.sha256_hex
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
