use std::sync::atomic::AtomicI32;

use tdl_core::{AppConfig, Namespace, StorageConfig, StorageKind};
use tdl_engine::{BackupOptions, CancelToken, MigrateOptions, MigrateSource, RecoverOptions};
use zeroize::Zeroizing;

use crate::cli::{BackupArgs, MigrateArgs, RecoverArgs};
use crate::commands::{
    interrupted_signal, run_cancellable, shutdown_after_run, spawn_signal_cancel_listener,
};
use crate::config::{BootstrapMode, bootstrap_engine};
use crate::exit_code::{CliError, CliExit};
use crate::output::{
    OutputConfig, write_stderr_line, write_stdout_json_pretty, write_stdout_jsonl_item,
    write_stdout_line,
};
use crate::prompt::{prompt_confirm_cancellable, prompt_password_cancellable};

pub async fn run_backup(
    args: BackupArgs,
    app: AppConfig,
    output: OutputConfig,
    _sig_num: &AtomicI32,
) -> Result<CliExit, CliError> {
    let cancel = CancelToken::new();
    let local_sig = spawn_signal_cancel_listener(cancel.clone());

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

    let boot = bootstrap_engine(app, BootstrapMode::AllowUnauthenticated, true).await?;
    let eng_cancel = boot.engine.cancel_token();
    let cancel_fwd = cancel.clone();
    let fwd_handle = tokio::spawn(async move {
        cancel_fwd.cancelled().await;
        eng_cancel.cancel();
    });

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
            write_stdout_line(&format!(
                "Backup written to '{}' ({} namespaces, {} bytes, encrypted={})",
                summary.output_path.display(),
                summary.namespaces_exported,
                summary.bytes_written,
                summary.encrypted
            ))?;
        }
        Ok(CliExit::Ok)
    }
    .await;

    fwd_handle.abort();
    shutdown_after_run(boot, &local_sig, res).await
}

pub async fn run_recover(
    args: RecoverArgs,
    app: AppConfig,
    output: OutputConfig,
    _sig_num: &AtomicI32,
) -> Result<CliExit, CliError> {
    let passphrase = args.passphrase.map(Zeroizing::new);
    let boot = bootstrap_engine(app, BootstrapMode::AllowUnauthenticated, true).await?;
    let cancel = boot.engine.cancel_token();
    let local_sig = spawn_signal_cancel_listener(cancel.clone());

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
            write_stdout_line(&format!(
                "Recovered {} namespace(s): {}",
                joined.len(),
                joined.join(", ")
            ))?;
        }
        Ok(CliExit::Ok)
    }
    .await;

    shutdown_after_run(boot, &local_sig, res).await
}

pub async fn run_migrate(
    args: MigrateArgs,
    app: AppConfig,
    output: OutputConfig,
    _sig_num: &AtomicI32,
) -> Result<CliExit, CliError> {
    if let Some(ref to_spec) = args.to {
        let parsed = StorageConfig::parse(to_spec)?;
        if parsed.kind != StorageKind::Sqlite {
            return Err(CliError::Usage(
                "TDL Next migrates legacy storage into SQLite + SecretStore (`--to` only accepts sqlite)".to_string(),
            ));
        }
    }

    let cancel = CancelToken::new();
    let local_sig = spawn_signal_cancel_listener(cancel.clone());

    if !args.yes {
        let confirmed = prompt_confirm_cancellable(
            "Migrate legacy Go tdl storage into SQLite + SecretStore (may overwrite existing namespaces)? Continue? [y/N]: ",
            false,
            &cancel,
            &local_sig,
        )
        .await?;
        if !confirmed {
            write_stderr_line("Migration canceled by user.")?;
            return Ok(CliExit::Ok);
        }
    }

    if let Some(sig) = interrupted_signal(&local_sig) {
        return Err(CliError::Signal(sig));
    }

    let source = match (&app.storage.kind, &app.storage.path) {
        (StorageKind::Bolt, Some(path)) => {
            if path.is_dir() {
                Some(MigrateSource::BoltDir(path.clone()))
            } else {
                Some(MigrateSource::LegacyBboltFile(path.clone()))
            }
        }
        (StorageKind::File, Some(path)) => Some(MigrateSource::FileKv(path.clone())),
        _ => Some(MigrateSource::Auto),
    };

    let boot = bootstrap_engine(app, BootstrapMode::AllowUnauthenticated, true).await?;
    let eng_cancel = boot.engine.cancel_token();
    let cancel_fwd = cancel.clone();
    let fwd_handle = tokio::spawn(async move {
        cancel_fwd.cancelled().await;
        eng_cancel.cancel();
    });

    let res: Result<CliExit, CliError> = async {
        let report = run_cancellable(
            &cancel,
            &local_sig,
            boot.engine.migrate_legacy(MigrateOptions {
                source,
                passphrase: args.passphrase.map(Zeroizing::new),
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
            write_stdout_line(&format!(
                "Migrated {} namespace(s): {}",
                joined.len(),
                joined.join(", ")
            ))?;
        }
        Ok(CliExit::Ok)
    }
    .await;

    fwd_handle.abort();
    shutdown_after_run(boot, &local_sig, res).await
}
