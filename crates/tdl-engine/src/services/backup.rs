use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tdl_storage::{
    BackupManager, BackupOptions as StorageBackupOptions, MAX_BACKUP_UNCOMPRESSED_BYTES,
    RecoverReport, SecretStore, StorageHandle, reject_symlink_entry, validate_file_target_path,
};
use zeroize::Zeroizing;

use crate::config::EngineConfig;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::scheduler::now_unix_ms;
use crate::transfer_lock::{
    ExclusiveTransferLock, transfer_lock_path, try_exclusive_transfer_lock,
};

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
    #[serde(serialize_with = "crate::services::serialize_path_display")]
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
    let encrypted = opts.passphrase.is_some();
    let raw_dst = opts.dst.unwrap_or_else(|| PathBuf::from("."));

    let (resolved_dst, automatic) =
        tokio::task::spawn_blocking(move || resolve_and_validate_backup_dst(&raw_dst, encrypted))
            .await
            .map_err(|e| EngineError::Io(format!("resolve backup path task panicked: {e}")))??;

    let bundle = BackupManager::export_bundle(engine.storage(), engine.secrets()).await?;
    let namespaces_exported = bundle.namespaces.len();

    let storage_opts = StorageBackupOptions {
        passphrase: opts.passphrase,
        compression_level: opts.compression_level,
    };
    let (output_path, bytes_written) =
        tokio::task::spawn_blocking(move || -> Result<_, EngineError> {
            let path = if automatic {
                BackupManager::write_backup_unique(&bundle, &resolved_dst, &storage_opts)?
            } else {
                BackupManager::write_backup(&bundle, &resolved_dst, &storage_opts)?;
                resolved_dst
            };
            let len = fs::symlink_metadata(&path)
                .map_err(|e| EngineError::from_io_with_path(path.display().to_string(), e))?
                .len();
            Ok((path, len))
        })
        .await
        .map_err(|e| EngineError::Io(format!("backup write task panicked: {e}")))??;

    Ok(BackupSummary {
        output_path,
        encrypted,
        namespaces_exported,
        bytes_written,
    })
}

/// Import a backup without first rehydrating the session being repaired.
pub async fn recover_backup(
    config: &EngineConfig,
    storage: &StorageHandle,
    secrets: &SecretStore,
    opts: RecoverOptions,
) -> Result<RecoverReport, EngineError> {
    let cap_bytes = opts
        .max_uncompressed_bytes
        .unwrap_or(MAX_BACKUP_UNCOMPRESSED_BYTES);
    let bundle = tokio::task::spawn_blocking(move || {
        BackupManager::read_backup(
            &opts.file,
            opts.passphrase.as_deref().map(String::as_str),
            cap_bytes,
        )
    })
    .await
    .map_err(|e| EngineError::Io(format!("backup read task panicked: {e}")))??;
    let path = transfer_lock_path(storage, config);
    let ExclusiveTransferLock::Acquired(guard) = try_exclusive_transfer_lock(path).await? else {
        return Err(EngineError::InvalidInput(
            "cannot recover accounts while transfers or another recovery are active".into(),
        ));
    };
    // The import can outlive a cancelled CLI request. Keep its lock through commit or rollback.
    let storage = storage.clone();
    let secrets = secrets.clone();
    tokio::spawn(async move {
        let _guard = guard;
        BackupManager::import_bundle(&storage, &secrets, &bundle, now_unix_ms()).await
    })
    .await
    .map_err(|e| EngineError::Io(format!("backup import task panicked: {e}")))?
    .map_err(EngineError::from)
}

fn resolve_and_validate_backup_dst(
    raw: &Path,
    encrypted: bool,
) -> Result<(PathBuf, bool), EngineError> {
    let mut dst = resolve_backup_dst(raw)?;
    reject_symlink_entry(&dst)?;
    let automatic = dst.is_dir();
    if automatic {
        dst = dst.join(default_backup_filename(encrypted));
    }
    validate_file_target_path(&dst)?;
    Ok((dst, automatic))
}

fn resolve_backup_dst(raw: &Path) -> Result<PathBuf, EngineError> {
    if raw.as_os_str().is_empty() {
        return Err(EngineError::InvalidInput(
            "backup destination path must not be empty".to_string(),
        ));
    }
    if raw.is_relative() {
        let cwd = std::env::current_dir()?;
        Ok(if raw == Path::new(".") {
            cwd
        } else {
            cwd.join(raw)
        })
    } else {
        Ok(raw.to_path_buf())
    }
}

fn default_backup_filename(encrypted: bool) -> PathBuf {
    let unix_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let stamp = format_utc_backup_stamp(unix_secs);
    let ext = if encrypted {
        "backup.tdln.enc"
    } else {
        "backup.tdln"
    };
    PathBuf::from(format!("{stamp}.{ext}"))
}

fn format_utc_backup_stamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm (proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}-{hour:02}_{minute:02}_{second:02}")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::error::EngineError;

    use super::{format_utc_backup_stamp, resolve_and_validate_backup_dst};

    #[test]
    fn utc_backup_stamp_formats_epoch_and_leap_boundaries() {
        assert_eq!(format_utc_backup_stamp(0), "1970-01-01-00_00_00");
        assert_eq!(
            format_utc_backup_stamp(1_709_251_199),
            "2024-02-29-23_59_59"
        );
        assert_eq!(
            format_utc_backup_stamp(1_709_251_200),
            "2024-03-01-00_00_00"
        );
        assert_eq!(
            format_utc_backup_stamp(4_107_542_399),
            "2100-02-28-23_59_59"
        );
        assert_eq!(
            format_utc_backup_stamp(4_107_542_400),
            "2100-03-01-00_00_00"
        );
    }

    #[test]
    fn resolve_backup_dst_rejects_trailing_slash_on_missing_path_but_accepts_existing_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let existing_dir_slash = PathBuf::from(format!("{}/", tmp.path().display()));
        let (resolved, automatic) =
            resolve_and_validate_backup_dst(&existing_dir_slash, false).expect("existing dir");
        assert!(automatic);
        assert_eq!(resolved.parent(), Some(tmp.path()));

        let missing_dir_slash = PathBuf::from(format!("{}/", tmp.path().join("absent").display()));
        let missing_dir_dot = tmp.path().join("absent").join(".");
        // Use two missing components before `..` so Win32 lexical normalization does not
        // collapse the path back onto the existing `tmp.path()` directory.
        let missing_parent_ref = tmp.path().join("absent").join("nested").join("..");
        for bad in [&missing_dir_slash, &missing_dir_dot, &missing_parent_ref] {
            assert!(
                matches!(
                    resolve_and_validate_backup_dst(bad, true),
                    Err(EngineError::UnsafePath(_))
                ),
                "expected UnsafePath for {}",
                bad.display()
            );
        }
    }
}
