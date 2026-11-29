use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tdl_storage::{
    BackupManager, BackupOptions as StorageBackupOptions, MAX_BACKUP_UNCOMPRESSED_BYTES,
    RecoverReport, reject_symlink_entry,
};
use zeroize::Zeroizing;

use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::scheduler::now_unix_ms;

/// Options for writing a native `.backup.tdln` or encrypted `.backup.tdln.enc` archive.
#[derive(Clone, Default)]
pub struct BackupOptions {
    pub dst: Option<PathBuf>,
    pub passphrase: Option<Zeroizing<String>>,
    pub compression_level: i32,
}

impl std::fmt::Debug for BackupOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupOptions")
            .field("dst", &self.dst)
            .field("encrypted", &self.passphrase.is_some())
            .field("compression_level", &self.compression_level)
            .finish()
    }
}

/// Summary returned by `backup`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSummary {
    pub output_path: PathBuf,
    pub encrypted: bool,
    pub namespaces_exported: usize,
    pub bytes_written: u64,
}

/// Options for recovering a `.backup.tdln` or `.backup.tdln.enc` archive.
#[derive(Clone)]
pub struct RecoverOptions {
    pub file: PathBuf,
    pub passphrase: Option<Zeroizing<String>>,
    pub max_uncompressed_bytes: Option<usize>,
}

impl std::fmt::Debug for RecoverOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecoverOptions")
            .field("file", &self.file)
            .field("has_passphrase", &self.passphrase.is_some())
            .field("max_uncompressed_bytes", &self.max_uncompressed_bytes)
            .finish()
    }
}

pub(crate) async fn backup(
    engine: &EngineHandle,
    opts: BackupOptions,
) -> Result<BackupSummary, EngineError> {
    let raw_dst = match opts.dst {
        Some(p) => p,
        None => default_backup_filename(opts.passphrase.is_some()),
    };

    let mut resolved_dst = resolve_backup_dst(&raw_dst)?;
    if resolved_dst.is_dir() {
        resolved_dst = resolved_dst.join(default_backup_filename(opts.passphrase.is_some()));
    }
    reject_symlink_entry(&resolved_dst)?;

    let bundle = BackupManager::export_bundle(engine.storage(), engine.secrets()).await?;
    let namespaces_exported = bundle.namespaces.len();
    let encrypted = opts.passphrase.is_some();

    let storage_opts = StorageBackupOptions {
        passphrase: opts.passphrase,
        compression_level: opts.compression_level,
    };
    let dst_for_write = resolved_dst.clone();
    let bytes_written = tokio::task::spawn_blocking(move || -> Result<u64, EngineError> {
        BackupManager::write_backup(&bundle, &dst_for_write, &storage_opts)?;
        let len = fs::symlink_metadata(&dst_for_write)
            .map_err(|e| EngineError::from_io_with_path(dst_for_write.display().to_string(), e))?
            .len();
        Ok(len)
    })
    .await
    .map_err(|e| EngineError::Io(format!("backup write task panicked: {e}")))??;

    Ok(BackupSummary {
        output_path: resolved_dst,
        encrypted,
        namespaces_exported,
        bytes_written,
    })
}

pub(crate) async fn recover(
    engine: &EngineHandle,
    opts: RecoverOptions,
) -> Result<RecoverReport, EngineError> {
    let cap_bytes = opts
        .max_uncompressed_bytes
        .unwrap_or(MAX_BACKUP_UNCOMPRESSED_BYTES)
        .min(MAX_BACKUP_UNCOMPRESSED_BYTES);
    let file_path = opts.file.clone();
    let passphrase = opts.passphrase.clone();
    let bundle = tokio::task::spawn_blocking(move || -> Result<_, EngineError> {
        Ok(BackupManager::read_backup(
            &file_path,
            passphrase.as_deref().map(String::as_str),
            cap_bytes,
        )?)
    })
    .await
    .map_err(|e| EngineError::Io(format!("backup read task panicked: {e}")))??;
    let report =
        BackupManager::import_bundle(engine.storage(), engine.secrets(), &bundle, now_unix_ms())
            .await?;
    Ok(report)
}

fn resolve_backup_dst(raw: &Path) -> Result<PathBuf, EngineError> {
    if raw.as_os_str().is_empty() {
        return Err(EngineError::InvalidInput(
            "backup destination path must not be empty".to_string(),
        ));
    }
    if raw.is_relative() {
        let cwd = std::env::current_dir()?;
        Ok(cwd.join(raw))
    } else {
        Ok(raw.to_path_buf())
    }
}

fn default_backup_filename(encrypted: bool) -> PathBuf {
    let stamp = jiff::Zoned::now().strftime("%Y-%m-%d-%H_%M_%S");
    let ext = if encrypted {
        "backup.tdln.enc"
    } else {
        "backup.tdln"
    };
    PathBuf::from(format!("{stamp}.{ext}"))
}
