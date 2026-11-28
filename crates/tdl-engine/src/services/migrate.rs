use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tdl_core::StorageKind;
use tdl_storage::{
    BackupOptions as StorageBackupOptions, LegacyMeta, LegacyMigrator, LegacySourceKind,
    MAX_BACKUP_UNCOMPRESSED_BYTES, MigrationReport, reject_symlink_entry,
};
use zeroize::Zeroizing;

use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::scheduler::now_unix_ms;

const AUTO_IMPORT_META_KEY: &str = "legacy_auto_import_v1";

/// Explicit legacy Go `tdl` migration source selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrateSource {
    Auto,
    BoltDir(PathBuf),
    LegacyBboltFile(PathBuf),
    FileKv(PathBuf),
    BackupArchive(PathBuf),
}

/// Options for migrating legacy Go `tdl` data (`bolt`, `file`, `data.kv`, `.backup.tdl`).
#[derive(Clone, Default)]
pub struct MigrateOptions {
    pub source: Option<MigrateSource>,
    pub passphrase: Option<Zeroizing<String>>,
    pub max_uncompressed_bytes: Option<usize>,
}

impl std::fmt::Debug for MigrateOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MigrateOptions")
            .field("source", &self.source)
            .field("has_passphrase", &self.passphrase.is_some())
            .field("max_uncompressed_bytes", &self.max_uncompressed_bytes)
            .finish()
    }
}

/// Options for writing a Go-compatible `.backup.tdl` or encrypted `.backup.tdl.enc` archive.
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

/// Options for recovering a `.backup.tdl` or `.backup.tdl.enc` archive.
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

pub(crate) async fn migrate_legacy(
    engine: &EngineHandle,
    opts: MigrateOptions,
) -> Result<MigrationReport, EngineError> {
    let cap_bytes = opts
        .max_uncompressed_bytes
        .unwrap_or(MAX_BACKUP_UNCOMPRESSED_BYTES)
        .min(MAX_BACKUP_UNCOMPRESSED_BYTES);

    let sources = match opts.source {
        None | Some(MigrateSource::Auto) => resolve_auto_sources(engine)?,
        Some(MigrateSource::BoltDir(p)) => vec![LegacySourceKind::BoltDir(p)],
        Some(MigrateSource::LegacyBboltFile(p)) => vec![LegacySourceKind::LegacyBboltFile(p)],
        Some(MigrateSource::FileKv(p)) => vec![LegacySourceKind::FileKv(p)],
        Some(MigrateSource::BackupArchive(p)) => vec![LegacySourceKind::BackupArchive(p)],
    };

    if sources.is_empty() {
        return Err(EngineError::NotFound(
            "no legacy Go tdl storage sources detected".to_string(),
        ));
    }

    let mut combined = MigrationReport::default();
    let now_ms = now_unix_ms();
    for src in sources {
        let meta = read_legacy_source(
            &src,
            opts.passphrase.as_deref().map(String::as_str),
            cap_bytes,
        )?;
        let report =
            LegacyMigrator::import_meta(engine.storage(), engine.secrets(), &meta, now_ms).await?;
        merge_migration_reports(&mut combined, report);
    }

    Ok(combined)
}

pub(crate) async fn backup(
    engine: &EngineHandle,
    opts: BackupOptions,
) -> Result<BackupSummary, EngineError> {
    let raw_dst = match opts.dst {
        Some(p) => p,
        None => default_backup_filename(opts.passphrase.is_some()),
    };

    let resolved_dst = resolve_backup_dst(&raw_dst)?;
    reject_symlink_entry(&resolved_dst)?;

    let meta = LegacyMigrator::export_meta(engine.storage(), engine.secrets()).await?;
    let namespaces_exported = meta.len();
    let encrypted = opts.passphrase.is_some();

    let storage_opts = StorageBackupOptions {
        passphrase: opts.passphrase,
        compression_level: opts.compression_level,
    };
    LegacyMigrator::write_backup(&meta, &resolved_dst, &storage_opts)?;

    let bytes_written = fs::symlink_metadata(&resolved_dst)
        .map_err(|e| EngineError::from_io_with_path(resolved_dst.display().to_string(), e))?
        .len();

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
) -> Result<MigrationReport, EngineError> {
    let cap_bytes = opts
        .max_uncompressed_bytes
        .unwrap_or(MAX_BACKUP_UNCOMPRESSED_BYTES)
        .min(MAX_BACKUP_UNCOMPRESSED_BYTES);
    let meta = LegacyMigrator::read_backup(
        &opts.file,
        opts.passphrase.as_deref().map(String::as_str),
        cap_bytes,
    )?;
    let report =
        LegacyMigrator::import_meta(engine.storage(), engine.secrets(), &meta, now_unix_ms())
            .await?;
    Ok(report)
}

/// Idempotently auto-imports legacy `bolt` (`data/`) or `data.kv` sources on startup
/// when SQLite + `SecretStore` are empty and `"legacy_auto_import_v1"` has not yet been recorded.
pub(crate) async fn auto_import_legacy_on_startup(
    engine: &EngineHandle,
) -> Result<Option<MigrationReport>, EngineError> {
    if engine
        .storage()
        .get_app_metadata(AUTO_IMPORT_META_KEY)
        .await?
        .is_some()
    {
        return Ok(None);
    }

    let now_ms = now_unix_ms();
    let has_namespaces = !engine.storage().list_namespaces().await?.is_empty();
    let has_secrets = !engine.secrets().list_account_namespaces()?.is_empty();
    if has_namespaces || has_secrets {
        let marker = serde_json::json!({
            "status": "skipped_existing_accounts",
            "recorded_at_ms": now_ms,
        });
        engine
            .storage()
            .save_app_metadata(AUTO_IMPORT_META_KEY, &marker.to_string(), now_ms)
            .await?;
        engine.storage().flush().await?;
        return Ok(None);
    }

    let sources = LegacyMigrator::detect_sources(&engine.config().app.data_dir);
    if sources.is_empty() {
        return Ok(None);
    }

    let mut combined = MigrationReport::default();
    let mut imported_sources = Vec::new();
    for src in sources {
        let meta = read_legacy_source(&src, None, MAX_BACKUP_UNCOMPRESSED_BYTES)?;
        let report =
            LegacyMigrator::import_meta(engine.storage(), engine.secrets(), &meta, now_ms).await?;
        imported_sources.push(source_label(&src));
        merge_migration_reports(&mut combined, report);
    }

    let marker = serde_json::json!({
        "status": "imported",
        "sources": imported_sources,
        "sessions_imported": combined.sessions_imported,
        "recorded_at_ms": now_ms,
    });
    engine
        .storage()
        .save_app_metadata(AUTO_IMPORT_META_KEY, &marker.to_string(), now_ms)
        .await?;
    engine.storage().flush().await?;

    Ok(Some(combined))
}

fn resolve_auto_sources(engine: &EngineHandle) -> Result<Vec<LegacySourceKind>, EngineError> {
    let storage_cfg = &engine.config().app.storage;
    match storage_cfg.kind {
        StorageKind::Bolt => {
            if let Some(ref p) = storage_cfg.path {
                let meta = fs::symlink_metadata(p).map_err(|e| match e.kind() {
                    ErrorKind::NotFound => EngineError::NotFound(format!(
                        "bolt storage path '{}' not found",
                        p.display()
                    )),
                    _ => EngineError::from_io_with_path(p.display().to_string(), e),
                })?;
                if meta.file_type().is_symlink() {
                    return Err(EngineError::UnsafePath(format!(
                        "refusing symlink storage path '{}'",
                        p.display()
                    )));
                }
                if meta.is_dir() {
                    return Ok(vec![LegacySourceKind::BoltDir(p.clone())]);
                }
                return Ok(vec![LegacySourceKind::LegacyBboltFile(p.clone())]);
            }
        }
        StorageKind::File => {
            if let Some(ref p) = storage_cfg.path {
                return Ok(vec![LegacySourceKind::FileKv(p.clone())]);
            }
        }
        StorageKind::Sqlite => {}
    }

    Ok(LegacyMigrator::detect_sources(
        &engine.config().app.data_dir,
    ))
}

fn read_legacy_source(
    src: &LegacySourceKind,
    passphrase: Option<&str>,
    cap_bytes: usize,
) -> Result<LegacyMeta, EngineError> {
    let meta = match src {
        LegacySourceKind::BoltDir(p) => LegacyMigrator::read_bolt_dir(p)?,
        LegacySourceKind::LegacyBboltFile(p) => LegacyMigrator::read_legacy_bbolt(p)?,
        LegacySourceKind::FileKv(p) => LegacyMigrator::read_file_kv(p)?,
        LegacySourceKind::BackupArchive(p) => {
            LegacyMigrator::read_backup(p, passphrase, cap_bytes)?
        }
    };
    Ok(meta)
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
        "backup.tdl.enc"
    } else {
        "backup.tdl"
    };
    PathBuf::from(format!("{stamp}.{ext}"))
}

fn merge_migration_reports(acc: &mut MigrationReport, next: MigrationReport) {
    for ns in next.namespaces_imported {
        if !acc.namespaces_imported.contains(&ns) {
            acc.namespaces_imported.push(ns);
        }
    }
    acc.sessions_imported += next.sessions_imported;
    acc.peers_imported += next.peers_imported;
    acc.resume_entries_imported += next.resume_entries_imported;
    acc.extras_imported += next.extras_imported;
}

fn source_label(src: &LegacySourceKind) -> String {
    match src {
        LegacySourceKind::BoltDir(p) => format!("bolt_dir:{}", p.display()),
        LegacySourceKind::LegacyBboltFile(p) => format!("legacy_bbolt:{}", p.display()),
        LegacySourceKind::FileKv(p) => format!("file_kv:{}", p.display()),
        LegacySourceKind::BackupArchive(p) => format!("backup:{}", p.display()),
    }
}
