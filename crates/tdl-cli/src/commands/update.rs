use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use tdl_core::AppConfig;
use tdl_engine::{
    CancelToken, InstallChannel, UpdateCheckResult, UpdateNotifier, UpdateOptions, apply_update,
    check_update, update_check_disabled_by_env,
};

use crate::cli::{NotifySwitch, UpdateArgs};
use crate::commands::{interrupted_signal, run_cancellable, spawn_cancel_watcher};
use crate::exit_code::{CliError, CliExit};
use crate::notice::current_channel;
use crate::output::{OutputConfig, write_json, write_stdout_line};
use crate::prompt::prompt_confirm_or_eof_cancellable;
use crate::style::{Outcome, Paint};

pub async fn run(
    args: UpdateArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    if let Some(switch) = args.notify {
        return set_notify(switch == NotifySwitch::On, &app, &output);
    }
    let channel = current_channel();

    let cancel = CancelToken::new();
    let (local_sig, _guard) = spawn_cancel_watcher(cancel.clone(), sig_num);

    let mut opts = UpdateOptions {
        target_version: args.version,
        force: args.force,
        current_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        ..UpdateOptions::default()
    };

    let res: Result<CliExit, CliError> = async {
        if args.dry_run {
            let check =
                run_cancellable(&cancel, &local_sig, check_update(&app, opts, &cancel)).await?;
            if output.json || output.jsonl {
                write_json(&output, &check)?;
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
                let mut fields = format!(
                    "Current: {}\nLatest: {}\nAsset: {}",
                    check.current_version, check.latest_version, check.asset_name
                );
                if check.update_available
                    && let Some(cmd) = channel.managed_update_hint(&check.latest_version)
                {
                    fields.push_str(&format!("\nUpdate with: {cmd}"));
                }
                write_stdout_line(&paint.receipt(outcome, &headline, &[]))?;
                write_stdout_line(&paint.fields(&fields))?;
            }
            Ok(CliExit::Ok)
        } else {
            let proceed = if !args.force && !channel.self_updates() {
                // A package manager or image owns this binary: replacing it here would leave
                // the manager's records stale, so point at the manager's own command.
                let check = run_cancellable(
                    &cancel,
                    &local_sig,
                    check_update(&app, opts.clone(), &cancel),
                )
                .await?;
                report_managed(&output, &check, &channel)?;
                false
            } else if args.yes {
                true
            } else {
                let check = run_cancellable(
                    &cancel,
                    &local_sig,
                    check_update(&app, opts.clone(), &cancel),
                )
                .await?;
                if !check.update_available && !args.force {
                    report_up_to_date(&output, &check)?;
                    false
                } else {
                    let confirmed = prompt_confirm_or_eof_cancellable(
                        &format!(
                            "Update tdln {} -> {}? [y/N]: ",
                            check.current_version, check.latest_version
                        ),
                        &cancel,
                        &local_sig,
                    )
                    .await?;
                    match confirmed {
                        Some(true) => {
                            // Pin exact confirmed tag to avoid TOCTOU release drift and `/releases` fallback.
                            opts.target_version = Some(check.latest_version);
                            true
                        }
                        Some(false) => {
                            if output.json || output.jsonl {
                                write_json(&output, &check)?;
                            } else {
                                write_stdout_line(&Paint::stdout(&output).receipt(
                                    Outcome::Partial,
                                    "Update canceled",
                                    &[format!("latest {}", check.latest_version)],
                                ))?;
                            }
                            false
                        }
                        None => {
                            return Err(CliError::Usage(
                                "update requires confirmation; pass --yes to apply or --dry-run to inspect"
                                    .to_string(),
                            ));
                        }
                    }
                }
            };

            if !proceed {
                Ok(CliExit::Ok)
            } else {
                let apply =
                    run_cancellable(&cancel, &local_sig, apply_update(&app, opts, &cancel)).await?;
                if output.json || output.jsonl {
                    write_json(&output, &apply)?;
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

    if res.is_ok()
        && let Some(sig) = interrupted_signal(&local_sig)
    {
        return Err(CliError::Signal(sig));
    }
    res
}

fn report_up_to_date(output: &OutputConfig, check: &UpdateCheckResult) -> Result<(), CliError> {
    if output.json || output.jsonl {
        write_json(output, check)
    } else {
        write_stdout_line(&Paint::stdout(output).receipt(
            Outcome::Ok,
            &format!("Already up to date at {}", check.current_version),
            &[format!("latest {}", check.latest_version)],
        ))
    }
}

/// Reports a release for a binary `tdln update` leaves to its package manager or image.
fn report_managed(
    output: &OutputConfig,
    check: &UpdateCheckResult,
    channel: &InstallChannel,
) -> Result<(), CliError> {
    let hint = channel.managed_update_hint(&check.latest_version);
    let Some(cmd) = hint.filter(|_| check.update_available) else {
        return report_up_to_date(output, check);
    };
    if output.json || output.jsonl {
        return write_json(output, check);
    }
    let paint = Paint::stdout(output);
    write_stdout_line(&paint.receipt(
        Outcome::Partial,
        &format!("tdln {} is available", check.latest_version),
        &[format!("installed with {}", channel.label())],
    ))?;
    write_stdout_line(&paint.fields(&format!(
        "Update with: {cmd}\nOr: tdln update --force replaces this binary anyway"
    )))
}

/// `tdln update --notify on|off`: saves the switch for this data directory.
fn set_notify(on: bool, app: &AppConfig, output: &OutputConfig) -> Result<CliExit, CliError> {
    UpdateNotifier::new(app.clone(), env!("CARGO_PKG_VERSION"), current_channel())
        .set_enabled(on)?;
    if output.json || output.jsonl {
        write_json(output, &serde_json::json!({ "notify": on }))?;
        return Ok(CliExit::Ok);
    }
    let detail = if !on {
        "tdln update --notify on brings them back".to_string()
    } else if update_check_disabled_by_env(|k| std::env::var(k).ok()) {
        "TDLN_NO_UPDATE_CHECK or CI still keeps them off in this shell".to_string()
    } else {
        String::new()
    };
    write_stdout_line(&Paint::stdout(output).receipt(
        Outcome::Ok,
        if on {
            "Update notices on"
        } else {
            "Update notices off"
        },
        &[detail],
    ))?;
    Ok(CliExit::Ok)
}
