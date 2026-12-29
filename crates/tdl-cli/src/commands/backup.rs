use std::io::{self, IsTerminal};
use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use tdl_core::{AppConfig, Namespace, format_binary_bytes};
use tdl_engine::{
    BackupOptions, CancelToken, EngineConfig, RecoverOptions, recover_backup_in_data_dir,
};
use tdl_storage::BackupManager;
use zeroize::Zeroizing;

use crate::cancel::{OnCancel, finish_command, interrupted_signal, spawn_cancel_watcher};
use crate::cli::{BackupArgs, RecoverArgs};
use crate::config::{BootstrapPreset, bootstrap};
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, write_json, write_stdout_line};
use crate::prompt::prompt_password_cancellable;
use crate::style::{Outcome, Paint, count};

pub(super) async fn run_backup(
    args: BackupArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let cancel = CancelToken::new();
    let (local_sig, _guard) = spawn_cancel_watcher(cancel.clone(), sig_num);

    let passphrase = match (args.secret.passphrase, args.encrypt) {
        (Some(p), _) => Some(validate_non_empty_passphrase(Zeroizing::new(p))?),
        (None, true) => Some(validate_non_empty_passphrase(
            prompt_password_cancellable(
                "Enter backup encryption passphrase: ",
                &cancel,
                &local_sig,
            )
            .await?,
        )?),
        (None, false) => None,
    };

    if let Some(sig) = interrupted_signal(&local_sig) {
        return Err(CliError::Signal(sig));
    }

    let boot = bootstrap(app, BootstrapPreset::Session, &cancel, &local_sig).await?;

    let res: Result<CliExit, CliError> = async {
        let summary = OnCancel::Drop
            .run(
                &cancel,
                &local_sig,
                boot.engine.backup(BackupOptions {
                    dst: args.dst,
                    passphrase,
                    ..BackupOptions::default()
                }),
            )
            .await?;

        if output.json || output.jsonl {
            write_json(&output, &summary)?;
        } else {
            write_stdout_line(
                &Paint::stdout(&output).receipt(
                    Outcome::Ok,
                    &format!("Backup written to '{}'", summary.output_path.display()),
                    &[
                        count(summary.namespaces_exported, "namespace"),
                        format_binary_bytes(summary.bytes_written),
                        if summary.encrypted {
                            "encrypted"
                        } else {
                            "not encrypted"
                        }
                        .into(),
                    ],
                ),
            )?;
        }
        Ok(CliExit::Ok)
    }
    .await;

    finish_command(boot.shutdown(), &cancel, &local_sig, res).await
}

fn validate_non_empty_passphrase(
    passphrase: Zeroizing<String>,
) -> Result<Zeroizing<String>, CliError> {
    if passphrase.trim().is_empty() {
        return Err(CliError::Usage(
            "backup passphrase must not be empty; provide a non-empty passphrase or unset TDLN_BACKUP_PASSPHRASE"
                .to_string(),
        ));
    }
    Ok(passphrase)
}

async fn recover_options(
    args: RecoverArgs,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<RecoverOptions, CliError> {
    let mut options = RecoverOptions {
        file: args.file,
        passphrase: None,
        max_uncompressed_bytes: None,
        replace_corrupt: args.replace_corrupt,
    };
    let passphrase = if let Some(value) = args.secret.passphrase {
        Zeroizing::new(value)
    } else {
        let path = options.file.clone();
        let encrypted = tokio::task::spawn_blocking(move || BackupManager::is_encrypted(&path))
            .await
            .map_err(|e| CliError::General(format!("backup probe failed: {e}")))?
            .map_err(tdl_engine::EngineError::from)?;
        if !encrypted {
            return Ok(options);
        }
        if !io::stdin().is_terminal() {
            return Err(CliError::Usage(
                "encrypted backup requires a passphrase; set TDLN_BACKUP_PASSPHRASE or pass --passphrase in non-interactive mode"
                    .to_string(),
            ));
        }
        prompt_password_cancellable("Enter backup decryption passphrase: ", cancel, local_sig)
            .await?
    };
    options.passphrase = Some(validate_non_empty_passphrase(passphrase)?);
    Ok(options)
}

pub(super) async fn run_recover(
    args: RecoverArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let cancel = CancelToken::new();
    let (local_sig, _guard) = spawn_cancel_watcher(cancel.clone(), sig_num);
    let options = recover_options(args, &cancel, &local_sig).await?;

    if let Some(sig) = interrupted_signal(&local_sig) {
        return Err(CliError::Signal(sig));
    }

    let config = EngineConfig::from_app_config(app)?;
    // Recovery owns a cross-process lock through import or rollback and
    // writer shutdown. Wait for it to finish even when a signal arrives.
    let result = recover_backup_in_data_dir(&config, options, &cancel).await;
    if let Some(sig) = interrupted_signal(&local_sig) {
        let paths = match &result {
            Ok(report) => &report.quarantined_paths,
            Err(tdl_engine::EngineError::Recovery { paths, .. }) => paths,
            Err(_) => return Err(CliError::Signal(sig)),
        };
        for path in paths {
            let _ = crate::output::write_stderr_line(&format!("Quarantined: {path:?}"));
        }
        return Err(CliError::Signal(sig));
    }
    let report = result?;

    if output.json || output.jsonl {
        write_json(&output, &report)?;
    } else {
        let joined: Vec<&str> = report
            .namespaces_imported
            .iter()
            .map(Namespace::as_str)
            .collect();
        let mut details = vec![joined.join(", ")];
        if !report.quarantined_paths.is_empty() {
            details.push(format!(
                "quarantined {}",
                count(report.quarantined_paths.len(), "file")
            ));
        }
        write_stdout_line(&Paint::stdout(&output).receipt(
            Outcome::Ok,
            &format!("Recovered {}", count(joined.len(), "namespace")),
            &details,
        ))?;
        for path in &report.quarantined_paths {
            write_stdout_line(&format!("Quarantined: {}", path.display()))?;
        }
    }
    Ok(CliExit::Ok)
}
