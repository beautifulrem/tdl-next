use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use tdl_core::AppConfig;
use tdl_engine::{
    CancelToken, InstallChannel, UpdateApplyResult, UpdateCheckResult, UpdateNotifier,
    UpdateOptions, apply_update, check_update, update_check_disabled_by_env,
};

use crate::cancel::{OnCancel, interrupted_signal, spawn_cancel_watcher};
use crate::cli::{NotifySwitch, UpdateArgs};
use crate::exit_code::{CliError, CliExit};
use crate::notice::current_channel_async;
use crate::output::{OutputConfig, write_json, write_stdout_line};
use crate::prompt::prompt_confirm_or_eof_cancellable;
use crate::style::{Outcome, Paint};

pub(crate) async fn run(
    args: UpdateArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    if let Some(switch) = args.notify {
        return set_notify(switch == NotifySwitch::On, &app, &output).await;
    }
    let channel = current_channel_async().await;
    let cancel = CancelToken::new();
    let (local_sig, _guard) = spawn_cancel_watcher(cancel.clone(), sig_num);

    let opts = UpdateOptions {
        target_version: args.version,
        force: args.force,
        current_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        ..UpdateOptions::default()
    };

    let res = if args.dry_run {
        run_dry_run(&app, opts, &channel, &output, &cancel, &local_sig).await
    } else {
        run_apply(&app, opts, args.yes, &channel, &output, &cancel, &local_sig).await
    };

    if res.is_ok()
        && let Some(sig) = interrupted_signal(&local_sig)
    {
        return Err(CliError::Signal(sig));
    }
    res
}

async fn run_dry_run(
    app: &AppConfig,
    opts: UpdateOptions,
    channel: &InstallChannel,
    output: &OutputConfig,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<CliExit, CliError> {
    let pinned = opts.target_version.is_some();
    let check = OnCancel::Drain
        .run(cancel, local_sig, check_update(app, opts, cancel))
        .await?;
    if output.json || output.jsonl {
        write_json(output, &check)?;
        return Ok(CliExit::Ok);
    }
    let paint = Paint::stdout(output);
    let (outcome, headline) = if check.update_available {
        (
            Outcome::Partial,
            format!(
                "Update available: {} -> {}",
                check.current_version, check.latest_version
            ),
        )
    } else {
        (
            Outcome::Ok,
            format!("Up to date at {}", check.current_version),
        )
    };
    let mut fields = format!(
        "Current: {}\nLatest: {}\nAsset: {}",
        check.current_version, check.latest_version, check.asset_name
    );
    if check.update_available
        && let Some(hint) = managed_guidance(channel, &check.latest_version, pinned)
    {
        fields.push_str(&format!("\n{hint}"));
    }
    write_stdout_line(&paint.receipt(outcome, &headline, &[]))?;
    write_stdout_line(&paint.fields(&fields))?;
    Ok(CliExit::Ok)
}

async fn run_apply(
    app: &AppConfig,
    mut opts: UpdateOptions,
    yes: bool,
    channel: &InstallChannel,
    output: &OutputConfig,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<CliExit, CliError> {
    if !opts.force && !channel.self_updates() {
        // A package manager or image owns this binary: replacing it here would leave
        // the manager's records stale, so point at the manager's own command.
        let pinned = opts.target_version.is_some();
        let check = OnCancel::Drain
            .run(cancel, local_sig, check_update(app, opts, cancel))
            .await?;
        report_managed(output, &check, channel, pinned)?;
        return Ok(CliExit::Ok);
    }
    if !yes && !confirm_update(app, &mut opts, output, cancel, local_sig).await? {
        return Ok(CliExit::Ok);
    }
    let apply = OnCancel::Drain
        .run(cancel, local_sig, apply_update(app, opts, cancel))
        .await?;
    if output.json || output.jsonl {
        // A no-op with --yes is also a version check. Keep the original
        // receipt fields for scripts that inspect updated or check directly.
        #[derive(serde::Serialize)]
        struct Receipt<'a> {
            #[serde(flatten)]
            apply: &'a UpdateApplyResult,
            #[serde(flatten)]
            unchanged: Option<&'a UpdateCheckResult>,
        }
        write_json(
            output,
            &Receipt {
                apply: &apply,
                unchanged: (!apply.updated).then_some(&apply.check),
            },
        )?;
    } else if apply.updated {
        write_stdout_line(&Paint::stdout(output).receipt(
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

async fn confirm_update(
    app: &AppConfig,
    opts: &mut UpdateOptions,
    output: &OutputConfig,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<bool, CliError> {
    let check = OnCancel::Drain
        .run(cancel, local_sig, check_update(app, opts.clone(), cancel))
        .await?;
    if !check.update_available && !opts.force {
        report_up_to_date(output, &check)?;
        return Ok(false);
    }
    let confirmed = prompt_confirm_or_eof_cancellable(
        &format!(
            "Update tdln {} -> {}? [y/N]: ",
            check.current_version, check.latest_version
        ),
        cancel,
        local_sig,
    )
    .await?;
    match confirmed {
        Some(true) => {
            // Pin exact confirmed tag to avoid TOCTOU release drift and `/releases` fallback.
            opts.target_version = Some(check.latest_version);
            Ok(true)
        }
        Some(false) => {
            if output.json || output.jsonl {
                write_json(output, &check)?;
            } else {
                write_stdout_line(&Paint::stdout(output).receipt(
                    Outcome::Partial,
                    "Update canceled",
                    &[format!("latest {}", check.latest_version)],
                ))?;
            }
            Ok(false)
        }
        None => Err(CliError::Usage(
            "update requires confirmation; pass --yes to apply or --dry-run to inspect".to_string(),
        )),
    }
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
fn managed_guidance(channel: &InstallChannel, version: &str, pinned: bool) -> Option<String> {
    if let Some(cmd) = channel.managed_update_hint_for(version, pinned) {
        return Some(format!("Update with: {cmd}"));
    }
    match channel {
        InstallChannel::Node { .. } => Some(format!(
            "Prerelease {version} is not published on npm. Use the release archive for this version."
        )),
        InstallChannel::Homebrew { .. } | InstallChannel::Scoop | InstallChannel::Winget => Some(
            format!("For an exact version, use the release archive for {version}."),
        ),
        _ => None,
    }
}

fn report_managed(
    output: &OutputConfig,
    check: &UpdateCheckResult,
    channel: &InstallChannel,
    pinned: bool,
) -> Result<(), CliError> {
    let hint = managed_guidance(channel, &check.latest_version, pinned);
    let Some(hint) = hint.filter(|_| check.update_available) else {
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
    let version = if pinned {
        format!(" -v {}", check.latest_version)
    } else {
        String::new()
    };
    write_stdout_line(&paint.fields(&format!(
        "{hint}\nOr: tdln update{version} --force replaces this binary anyway"
    )))
}

/// `tdln update --notify on|off`: saves the switch for this data directory.
async fn set_notify(on: bool, app: &AppConfig, output: &OutputConfig) -> Result<CliExit, CliError> {
    let channel = current_channel_async().await;
    let app_owned = app.clone();
    tokio::task::spawn_blocking(move || {
        UpdateNotifier::new(app_owned, env!("CARGO_PKG_VERSION"), channel).set_enabled(on)
    })
    .await
    .map_err(|e| CliError::General(format!("update notify task failed: {e}")))??;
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
