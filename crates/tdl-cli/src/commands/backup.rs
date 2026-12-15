use std::fs::File;
use std::io::{self, IsTerminal, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use tdl_core::{AppConfig, Namespace, format_binary_bytes};
use tdl_engine::{BackupOptions, CancelToken, EngineConfig, RecoverOptions, recover_backup};
use tdl_storage::has_encrypted_backup_magic;
use zeroize::Zeroizing;

use crate::cli::{BackupArgs, RecoverArgs};
use crate::commands::{
    finish_command, interrupted_signal, run_cancellable, shutdown_after_run, spawn_cancel_watcher,
};
use crate::config::{BootstrapPreset, bootstrap, open_local_stores};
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

    shutdown_after_run(boot, &cancel, &local_sig, res).await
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

fn is_encrypted_backup_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(fd_meta) = file.metadata() else {
        return false;
    };
    if !fd_meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if (meta.dev(), meta.ino()) != (fd_meta.dev(), fd_meta.ino()) {
            return false;
        }
    }
    let mut prefix = [0u8; 8];
    file.read_exact(&mut prefix)
        .is_ok_and(|()| has_encrypted_backup_magic(&prefix))
}

pub(super) async fn run_recover(
    args: RecoverArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let cancel = CancelToken::new();
    let (local_sig, _guard) = spawn_cancel_watcher(cancel.clone(), sig_num);
    let passphrase = match args.secret.passphrase {
        Some(p) => Some(validate_non_empty_passphrase(Zeroizing::new(p))?),
        None => {
            let probe_path = args.file.clone();
            let is_encrypted =
                tokio::task::spawn_blocking(move || is_encrypted_backup_file(&probe_path))
                    .await
                    .unwrap_or(false);
            if is_encrypted {
                if io::stdin().is_terminal() {
                    Some(validate_non_empty_passphrase(
                        prompt_password_cancellable(
                            "Enter backup decryption passphrase: ",
                            &cancel,
                            &local_sig,
                        )
                        .await?,
                    )?)
                } else {
                    return Err(CliError::Usage(
                        "encrypted backup requires a passphrase; set TDLN_BACKUP_PASSPHRASE or pass --passphrase in non-interactive mode"
                            .to_string(),
                    ));
                }
            } else {
                None
            }
        }
    };

    if let Some(sig) = interrupted_signal(&local_sig) {
        return Err(CliError::Signal(sig));
    }

    let config = EngineConfig::from_app_config(app)?;
    let (storage, secrets) =
        open_local_stores(&config.app, &cancel, tdl_storage::SecretStoreUse::Recover).await?;
    let res: Result<CliExit, CliError> = async {
        let report = run_cancellable(
            &cancel,
            &local_sig,
            recover_backup(
                &config,
                &storage,
                &secrets,
                RecoverOptions {
                    file: args.file,
                    passphrase,
                    max_uncompressed_bytes: None,
                },
            ),
        )
        .await?;

        if output.json || output.jsonl {
            write_json(&output, &report)?;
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

    finish_command(
        async { Ok(storage.shutdown().await?) },
        &cancel,
        &local_sig,
        res,
    )
    .await
}
