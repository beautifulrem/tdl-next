use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tdl_core::TransferId;
use tdl_storage::{decode_path, encode_path};

use super::discover::{DiscoveredFile, FileIdentity, ValidatedThumb};
use crate::disk::{move_file_checked, rename_noreplace};
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::scheduler::now_unix_ms;

const JOURNAL_PREFIX: &str = "upload_rm_recovery:";

#[derive(Debug, Serialize, Deserialize)]
struct Journal {
    source: String,
    quarantine: String,
    identity: FileIdentity,
}

pub(super) async fn recover_pending(engine: &EngineHandle) -> Result<(), EngineError> {
    let _lock = acquire_lock(engine).await?;
    let entries = engine
        .storage()
        .list_app_metadata_prefix(JOURNAL_PREFIX)
        .await?;
    for (key, raw) in entries {
        let recovered = async {
            let journal: Journal = serde_json::from_str(&raw).map_err(|e| {
                EngineError::Io(format!("invalid upload removal journal '{key}': {e}"))
            })?;
            let source = decode_path(&journal.source)?;
            let quarantine = decode_path(&journal.quarantine)?;
            tokio::task::spawn_blocking(move || {
                recover_entry(&source, &quarantine, &journal.identity)
            })
            .await
            .map_err(|e| EngineError::Io(format!("upload removal recovery task panicked: {e}")))?
        }
        .await;
        match recovered {
            Ok(()) => {
                engine.storage().delete_app_metadata(&key).await?;
            }
            Err(err) => {
                tracing::warn!(key, %err, "preserving unresolved upload removal journal");
            }
        }
    }
    Ok(())
}

pub(super) async fn remove_source(
    engine: &EngineHandle,
    file: &DiscoveredFile,
    expected: Option<&FileIdentity>,
) -> Result<bool, EngineError> {
    let identity = expected.copied().unwrap_or(file.identity);
    remove_verified_path(engine, &file.canon_path, identity, &file.path).await
}

pub(super) async fn remove_thumbnail(
    engine: &EngineHandle,
    thumb: &ValidatedThumb,
) -> Result<bool, EngineError> {
    remove_verified_path(engine, &thumb.canon_path, thumb.identity, &thumb.path).await
}

async fn remove_verified_path(
    engine: &EngineHandle,
    source: &Path,
    identity: FileIdentity,
    display_path: &Path,
) -> Result<bool, EngineError> {
    let _lock = acquire_lock(engine).await?;
    let source = source.to_path_buf();
    let quarantine = quarantine_path(&source)?;
    let journal = Journal {
        source: encode_path(&source),
        quarantine: encode_path(&quarantine),
        identity,
    };
    let raw = serde_json::to_string(&journal)
        .map_err(|e| EngineError::Io(format!("serialize upload removal journal: {e}")))?;
    // A later upload of this path must not overwrite a still-unresolved recovery entry.
    let key = format!("{JOURNAL_PREFIX}{}", TransferId::new());
    if let Err(err) = engine
        .storage()
        .save_app_metadata(&key, &raw, now_unix_ms())
        .await
    {
        let _ = std::fs::remove_file(&quarantine);
        return Err(err.into());
    }

    let source_for_removal = source.clone();
    let quarantine_for_removal = quarantine.clone();
    let result = tokio::task::spawn_blocking(move || {
        execute_removal(
            &source_for_removal,
            &quarantine_for_removal,
            &journal.identity,
        )
    })
    .await
    .map_err(|e| EngineError::Io(format!("upload source removal task panicked: {e}")))?;
    match result {
        Ok(RemovalOutcome::Removed) => {
            engine.storage().delete_app_metadata(&key).await?;
            Ok(true)
        }
        Ok(RemovalOutcome::Missing) => {
            let _ = std::fs::remove_file(&quarantine);
            engine.storage().delete_app_metadata(&key).await?;
            Ok(false)
        }
        Ok(RemovalOutcome::Restored) => {
            engine.storage().delete_app_metadata(&key).await?;
            Err(EngineError::UnsafePath(format!(
                "upload source '{}' changed after upload; refusing to remove it",
                display_path.display()
            )))
        }
        Err(err) => Err(err),
    }
}

async fn acquire_lock(engine: &EngineHandle) -> Result<std::fs::File, EngineError> {
    let dir = &engine.config().app.data_dir;
    tdl_storage::ensure_secure_dir(dir)?;
    let path = dir.join("upload-rm.lock");
    let file = tdl_storage::open_secure_rw(&path)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(EngineError::from_io_with_path(
                    path.display().to_string(),
                    err,
                ));
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemovalOutcome {
    Removed,
    Missing,
    Restored,
}

fn execute_removal(
    source: &Path,
    quarantine: &Path,
    identity: &FileIdentity,
) -> Result<RemovalOutcome, EngineError> {
    match rename_source(source, quarantine) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RemovalOutcome::Missing);
        }
        Err(err) => {
            return Err(EngineError::from_io_with_path(
                source.display().to_string(),
                err,
            ));
        }
    }
    let meta = std::fs::symlink_metadata(quarantine)
        .map_err(|e| EngineError::from_io_with_path(quarantine.display().to_string(), e))?;
    if !meta.file_type().is_symlink() && meta.is_file() && identity.matches(quarantine, &meta) {
        #[cfg(windows)]
        clear_windows_readonly(quarantine)?;
        std::fs::remove_file(quarantine)
            .map_err(|e| EngineError::from_io_with_path(quarantine.display().to_string(), e))?;
        return Ok(RemovalOutcome::Removed);
    }
    restore_source(quarantine, source)?;
    Ok(RemovalOutcome::Restored)
}

fn recover_entry(
    source: &Path,
    quarantine: &Path,
    identity: &FileIdentity,
) -> Result<(), EngineError> {
    let meta = match std::fs::symlink_metadata(quarantine) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if path_entry_exists(source)? {
                let source_meta = std::fs::symlink_metadata(source)
                    .map_err(|e| EngineError::from_io_with_path(source.display().to_string(), e))?;
                if !source_meta.file_type().is_symlink()
                    && source_meta.is_file()
                    && identity.matches(source, &source_meta)
                {
                    execute_removal(source, quarantine, identity)?;
                }
            }
            return Ok(());
        }
        Err(err) => {
            return Err(EngineError::from_io_with_path(
                quarantine.display().to_string(),
                err,
            ));
        }
    };
    if meta.file_type().is_symlink() {
        return Err(EngineError::UnsafePath(format!(
            "refusing to recover symlink quarantine '{}'",
            quarantine.display()
        )));
    }
    if meta.is_file() && identity.matches(quarantine, &meta) {
        #[cfg(windows)]
        clear_windows_readonly(quarantine)?;
        std::fs::remove_file(quarantine)
            .map_err(|e| EngineError::from_io_with_path(quarantine.display().to_string(), e))?;
        return Ok(());
    }
    if meta.is_file() && meta.len() == 0 && identity.size > 0 {
        // A reserved placeholder contains no source bytes, even if the user moved
        // the source elsewhere while the application was stopped.
        #[cfg(windows)]
        clear_windows_readonly(quarantine)?;
        std::fs::remove_file(quarantine)
            .map_err(|e| EngineError::from_io_with_path(quarantine.display().to_string(), e))?;
        if path_entry_exists(source)? {
            let source_meta = std::fs::symlink_metadata(source)
                .map_err(|e| EngineError::from_io_with_path(source.display().to_string(), e))?;
            if !source_meta.file_type().is_symlink()
                && source_meta.is_file()
                && identity.matches(source, &source_meta)
            {
                execute_removal(source, quarantine, identity)?;
            }
        }
        return Ok(());
    }
    if path_entry_exists(source)? {
        return Err(EngineError::UnsafePath(format!(
            "upload source '{}' and changed quarantine '{}' both exist; manual recovery required",
            source.display(),
            quarantine.display()
        )));
    }
    restore_source(quarantine, source)
}

#[cfg(windows)]
fn clear_windows_readonly(path: &Path) -> Result<(), EngineError> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| EngineError::from_io_with_path(path.display().to_string(), e))?;
    if meta.file_type().is_symlink() {
        return Err(EngineError::UnsafePath(format!(
            "refusing to change permissions on symlink quarantine '{}'",
            path.display()
        )));
    }
    let mut permissions = meta.permissions();
    if permissions.readonly() {
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions)
            .map_err(|e| EngineError::from_io_with_path(path.display().to_string(), e))?;
    }
    Ok(())
}

fn quarantine_path(source: &Path) -> std::io::Result<PathBuf> {
    let parent = source
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let path = parent.join(format!(
        ".tdln-rm-{}.tmp",
        TransferId::new().as_uuid().simple()
    ));
    // Reserve a placeholder where rename_noreplace is unavailable. Use the same
    // task-specific naming convention on every platform so discovery skips it.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    Ok(path)
}

fn rename_source(source: &Path, quarantine: &Path) -> std::io::Result<()> {
    match rename_noreplace(source, quarantine) {
        Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
            std::fs::rename(source, quarantine)
        }
        result => result,
    }
}

fn restore_source(quarantine: &Path, source: &Path) -> Result<(), EngineError> {
    move_file_checked(quarantine, source, false, || {
        format!(
            "refusing to overwrite '{}' while restoring upload source",
            source.display()
        )
    })
}

fn path_entry_exists(path: &Path) -> Result<bool, EngineError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(EngineError::from_io_with_path(
            path.display().to_string(),
            err,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::super::discover::collect_upload_files;
    use super::*;

    fn discover(path: &Path) -> DiscoveredFile {
        let mut file = collect_upload_files(&[path.to_path_buf()], &[], &[])
            .expect("discover")
            .pop()
            .expect("file");
        file.identity
            .fingerprint(&file.canon_path, None, None)
            .expect("fingerprint");
        file
    }

    #[test]
    fn recursive_upload_ignores_the_actual_quarantine_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let quarantine = quarantine_path(&dir.path().join("source.bin")).expect("quarantine");
        std::fs::write(&quarantine, b"pending removal").expect("write");
        let ordinary = dir.path().join("regular.tmp");
        std::fs::write(&ordinary, b"ordinary").expect("write");
        let files = collect_upload_files(&[dir.path().to_owned()], &[], &[]).expect("discover");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, ordinary);
        assert_eq!(discover(&quarantine).path, quarantine);
    }

    #[test]
    fn removal_deletes_the_confirmed_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        let file = discover(&source);
        assert_eq!(
            execute_removal(&source, &quarantine, &file.identity).expect("remove"),
            RemovalOutcome::Removed
        );
        assert!(!source.exists() && !quarantine.exists());
    }

    #[test]
    fn removal_restores_a_replacement() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write original");
        let file = discover(&source);
        std::fs::write(&source, b"replacement").expect("write replacement");
        assert_eq!(
            execute_removal(&source, &quarantine, &file.identity).expect("restore"),
            RemovalOutcome::Restored
        );
        assert_eq!(std::fs::read(&source).expect("read source"), b"replacement");
        assert!(!quarantine.exists());
    }

    #[test]
    fn removal_restores_same_length_edit_with_restored_mtime() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"first").expect("write first");
        let file = discover(&source);
        let saved = std::fs::FileTimes::new().set_modified(
            std::fs::metadata(&source)
                .expect("meta")
                .modified()
                .expect("mtime"),
        );
        std::fs::write(&source, b"other").expect("rewrite in place");
        std::fs::File::options()
            .write(true)
            .open(&source)
            .expect("open")
            .set_times(saved)
            .expect("restore mtime");
        assert_eq!(
            execute_removal(&source, &quarantine, &file.identity).expect("restore"),
            RemovalOutcome::Restored
        );
        assert_eq!(std::fs::read(&source).expect("read source"), b"other");
        assert!(!quarantine.exists());
    }

    #[test]
    fn recovery_completes_a_journal_written_before_rename() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        let file = discover(&source);
        recover_entry(&source, &quarantine, &file.identity).expect("recover");
        assert!(!source.exists() && !quarantine.exists());
    }

    #[test]
    fn recovery_cleans_a_windows_placeholder_before_rename() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        std::fs::write(&quarantine, b"").expect("write placeholder");
        let file = discover(&source);
        recover_entry(&source, &quarantine, &file.identity).expect("recover");
        assert!(!source.exists() && !quarantine.exists());
    }

    #[test]
    fn missing_source_does_not_get_replaced_by_an_empty_placeholder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        std::fs::write(&quarantine, b"").expect("placeholder");
        let file = discover(&source);
        std::fs::rename(&source, dir.path().join("moved.bin")).expect("move");
        recover_entry(&source, &quarantine, &file.identity).expect("recover");
        assert!(!source.exists() && !quarantine.exists());
    }

    #[test]
    fn recovery_legacy_journal_preserves_bytes() {
        for moved in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            let source = dir.path().join("source.bin");
            let q = dir.path().join("q");
            std::fs::write(&source, b"unsent").expect("write");
            let mut legacy = discover(&source).identity;
            // Journals persisted before content digests existed carry no fingerprint.
            legacy.sha256 = None;
            if moved {
                std::fs::rename(&source, &q).expect("simulate interrupted rename");
            }
            recover_entry(&source, &q, &legacy).expect("recover");
            assert_eq!(std::fs::read(&source).expect("source kept"), b"unsent");
            assert!(!q.exists());
        }
    }

    #[test]
    fn recovery_finishes_an_interrupted_removal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        let file = discover(&source);
        std::fs::rename(&source, &quarantine).expect("simulate interrupted rename");
        recover_entry(&source, &quarantine, &file.identity).expect("recover");
        assert!(!source.exists() && !quarantine.exists());
    }

    #[cfg(windows)]
    #[test]
    fn removal_and_recovery_clear_windows_readonly_attributes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        let mut permissions = std::fs::metadata(&source).expect("metadata").permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&source, permissions).expect("set readonly");
        let file = discover(&source);
        assert_eq!(
            execute_removal(&source, &quarantine, &file.identity).expect("remove"),
            RemovalOutcome::Removed
        );

        let recovery_source = dir.path().join("recovery.bin");
        let recovery_quarantine = dir.path().join("recovery-quarantine.tmp");
        std::fs::write(&recovery_source, b"original").expect("write recovery");
        let recovery_file = discover(&recovery_source);
        std::fs::rename(&recovery_source, &recovery_quarantine).expect("rename recovery");
        let mut permissions = std::fs::metadata(&recovery_quarantine)
            .expect("quarantine metadata")
            .permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&recovery_quarantine, permissions)
            .expect("set quarantine readonly");
        recover_entry(
            &recovery_source,
            &recovery_quarantine,
            &recovery_file.identity,
        )
        .expect("recover readonly quarantine");
        assert!(!recovery_source.exists() && !recovery_quarantine.exists());
    }

    #[test]
    fn recovery_preserves_a_new_file_at_the_source_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        let file = discover(&source);
        std::fs::rename(&source, &quarantine).expect("simulate interrupted rename");
        std::fs::write(&source, b"replacement").expect("write replacement");
        recover_entry(&source, &quarantine, &file.identity).expect("recover");
        assert_eq!(std::fs::read(&source).expect("read source"), b"replacement");
        assert!(!quarantine.exists());
    }
}
