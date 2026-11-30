use std::fs::File;
use std::io::{self, IsTerminal, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use tdl_core::{AppConfig, Namespace, format_binary_bytes};
use tdl_engine::{BackupOptions, CancelToken, RecoverOptions};
use tdl_storage::has_encrypted_backup_magic;
use zeroize::Zeroizing;

use crate::cli::{BackupArgs, RecoverArgs};
use crate::commands::{
    interrupted_signal, run_cancellable, shutdown_after_run, spawn_cancel_watcher,
};
use crate::config::{BootstrapMode, bootstrap_engine_cancellable};
use crate::exit_code::{CliError, CliExit};
use crate::output::{
    OutputConfig, write_stdout_json_pretty, write_stdout_jsonl_item, write_stdout_line,
};
use crate::prompt::prompt_password_cancellable;
use crate::style::{Outcome, Paint, count};

pub async fn run_backup(
    args: BackupArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let cancel = CancelToken::new();
    let local_sig = spawn_cancel_watcher(cancel.clone(), sig_num);

    let passphrase = match (args.passphrase, args.encrypt) {
        (Some(p), _) => Some(Zeroizing::new(p)),
        (None, true) => Some(
            prompt_password_cancellable(
                "Enter backup encryption passphrase: ",
                &cancel,
                &local_sig,
            )
            .await?,
        ),
        (None, false) => None,
    };

    if let Some(sig) = interrupted_signal(&local_sig) {
        return Err(CliError::Signal(sig));
    }

    let boot = bootstrap_engine_cancellable(
        app,
        BootstrapMode::AllowUnauthenticated,
        true,
        &cancel,
        &local_sig,
    )
    .await?;

    let res: Result<CliExit, CliError> = async {
        let summary = run_cancellable(
            &cancel,
            &local_sig,
            boot.engine.backup(BackupOptions {
                dst: args.dst,
                passphrase,
                ..BackupOptions::default()
            }),
        )
        .await?;

        if output.json {
            write_stdout_json_pretty(&summary)?;
        } else if output.jsonl {
            write_stdout_jsonl_item(&summary)?;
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

    shutdown_after_run(boot, &local_sig, res).await
}

fn is_encrypted_backup_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut prefix = [0u8; 8];
    file.read(&mut prefix)
        .is_ok_and(|n| n == 8 && has_encrypted_backup_magic(&prefix))
}

pub async fn run_recover(
    args: RecoverArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let cancel = CancelToken::new();
    let local_sig = spawn_cancel_watcher(cancel.clone(), sig_num);
    let passphrase = match args.passphrase {
        Some(p) => Some(Zeroizing::new(p)),
        None if io::stdin().is_terminal() && is_encrypted_backup_file(&args.file) => Some(
            prompt_password_cancellable(
                "Enter backup decryption passphrase: ",
                &cancel,
                &local_sig,
            )
            .await?,
        ),
        None => None,
    };

    if let Some(sig) = interrupted_signal(&local_sig) {
        return Err(CliError::Signal(sig));
    }

    let boot = bootstrap_engine_cancellable(
        app,
        BootstrapMode::AllowUnauthenticated,
        true,
        &cancel,
        &local_sig,
    )
    .await?;

    let res: Result<CliExit, CliError> = async {
        let report = run_cancellable(
            &cancel,
            &local_sig,
            boot.engine.recover(RecoverOptions {
                file: args.file,
                passphrase,
                max_uncompressed_bytes: None,
            }),
        )
        .await?;

        if output.json {
            write_stdout_json_pretty(&report)?;
        } else if output.jsonl {
            write_stdout_jsonl_item(&report)?;
        } else {
            let joined: Vec<&str> = report
                .namespaces_imported
                .iter()
                .map(Namespace::as_str)
                .collect();
            write_stdout_line(&Paint::stdout(&output).receipt(
                Outcome::Ok,
                &format!("Recovered {}", count(joined.len(), "namespace")),
                &[joined.join(", ")],
            ))?;
        }
        Ok(CliExit::Ok)
    }
    .await;

    shutdown_after_run(boot, &local_sig, res).await
}
