use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tdl_core::TransferId;
use tdl_storage::{decode_path, encode_path};

use crate::CancelToken;
use crate::disk::{
    dest_collision_key, move_file_checked, rename_noreplace, rename_over_placeholder,
};
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::services::file_identity::FileIdentity;

const JOURNAL_PREFIX: &str = "upload_rm_recovery:";

#[derive(Debug, Serialize, Deserialize)]
struct Journal {
    source: String,
    quarantine: String,
    identity: FileIdentity,
}

/// An unresolved source can be rediscovered as a different batch after the
/// other album members have been removed. Keep its exact confirmed identity.
/// Also returns the delivered files that are gone. Those deleted by this call are added to
/// `removed`.
pub(super) async fn pending_sources(
    engine: &EngineHandle,
    preview: bool,
    recover: bool,
    removed: &mut Vec<PathBuf>,
    cancel: &CancelToken,
) -> Result<(HashMap<PathBuf, Vec<FileIdentity>>, Vec<PathBuf>), EngineError> {
    let _lock = if preview {
        None
    } else {
        Some(acquire_lock(engine, cancel).await?)
    };
    let allowed_dirs = &engine.config().app.allowed_dirs;
    let roots = allowed_dirs.as_deref().map(crate::services::real_dirs);
    let mut pending = HashMap::<PathBuf, Vec<FileIdentity>>::new();
    let mut gone = Vec::new();
    let entries = engine
        .storage()
        .list_app_metadata_prefix(JOURNAL_PREFIX)
        .await?;
    for (key, raw) in entries {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let mut candidate = None;
        let mut moved_to = None;
        let recovered = async {
            let journal: Journal = serde_json::from_str(&raw).map_err(|e| {
                EngineError::Io(format!("invalid upload removal journal '{key}': {e}"))
            })?;
            let source = decode_path(&journal.source)?;
            if journal.identity.sha256.is_some() {
                candidate = Some((source.clone(), journal.identity));
            }
            // A file outside the allowed folders waits for a run that may change it.
            let outside = |roots: &Vec<PathBuf>| !roots.iter().any(|r| source.starts_with(r));
            if !recover || roots.as_ref().is_some_and(outside) {
                return Ok(None);
            }
            let quarantine = decode_path(&journal.quarantine)?;
            moved_to = Some(quarantine.clone());
            let cancel = cancel.clone();
            tokio::task::spawn_blocking(move || {
                let deleted = recover_entry(&source, &quarantine, &journal.identity, &cancel)?;
                let missing = entry_metadata(&source)?.is_none();
                Ok(Some((source, deleted, missing)))
            })
            .await
            .map_err(|e| EngineError::Io(format!("upload removal recovery task panicked: {e}")))?
        }
        .await;
        match recovered {
            Ok(Some((source, deleted, missing))) => {
                if deleted {
                    // A new file can already be at this path.
                    removed.push(source.clone());
                } else if missing {
                    engine.bus().warn(format!(
                        "'{}' was sent by an earlier `up --rm` and is no longer there",
                        source.display()
                    ));
                }
                if missing {
                    gone.push(source);
                }
                engine.storage().delete_app_metadata(&key).await?;
                continue;
            }
            Ok(None) => {}
            Err(EngineError::Canceled) => return Err(EngineError::Canceled),
            Err(err) => {
                tracing::warn!(key, %err, "preserving unresolved upload removal journal");
                // The hidden name may hold the only copy of the file.
                if let Some(path) = moved_to.filter(|path| path.exists()) {
                    engine.bus().warn(format!(
                        "an earlier `up --rm` left a source file at '{}'. Check it, then move or delete it ({err})",
                        path.display()
                    ));
                }
            }
        }
        if let Some((path, identity)) = candidate {
            pending.entry(path).or_default().push(identity);
        }
    }
    Ok((pending, gone))
}

/// Whether `path` is one of the `gone` files or a directory that held one.
pub(super) fn held_gone(path: &Path, gone: &[PathBuf]) -> bool {
    let resolved = std::fs::canonicalize(path).or_else(|err| {
        let name = path.file_name().ok_or(err)?;
        std::fs::canonicalize(parent_dir(path)).map(|parent| parent.join(name))
    });
    // The name of a missing file cannot be resolved to the case it had on disk.
    let key = |path: &Path| dest_collision_key(path).into_path();
    resolved.is_ok_and(|path| {
        let path = key(&path);
        gone.iter().any(|file| key(file).starts_with(&path))
    })
}

pub(super) struct Removal<'a> {
    pub(super) source: &'a Path,
    pub(super) display_path: &'a Path,
    pub(super) identity: FileIdentity,
}

pub(super) async fn remove_batch(
    engine: &EngineHandle,
    files: Vec<Removal<'_>>,
    removed: &mut Vec<PathBuf>,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    if files.is_empty() {
        return Ok(());
    }
    // Delivery is already recorded. Honor cancellation while waiting, then
    // finish journaling the whole batch before removing any of its members.
    let _lock = acquire_lock(engine, cancel).await?;
    let mut entries = Vec::with_capacity(files.len());
    let mut pending = Vec::with_capacity(files.len());
    for file in files {
        let quarantine = quarantine_path(file.source);
        let journal = Journal {
            source: encode_path(file.source),
            quarantine: encode_path(&quarantine),
            identity: file.identity,
        };
        let raw = serde_json::to_string(&journal)
            .map_err(|e| EngineError::Io(format!("serialize upload removal journal: {e}")))?;
        let key = format!("{JOURNAL_PREFIX}{}", TransferId::new());
        entries.push((key.clone(), raw));
        pending.push((key, file, quarantine));
    }
    // A retry discovers a different album as soon as one source disappears.
    // Journal the complete authorized set before renaming the first file.
    engine
        .storage()
        .save_app_metadata_batch(entries, tdl_core::now_unix_ms())
        .await?;
    for (key, file, quarantine) in pending {
        let source = file.source.to_owned();
        let identity = file.identity;
        let cancel = cancel.clone();
        let result = tokio::task::spawn_blocking(move || {
            execute_removal(&source, &quarantine, &identity, &cancel)
        })
        .await
        .map_err(|e| EngineError::Io(format!("upload source removal task panicked: {e}")))??;
        if result == RemovalOutcome::Removed {
            removed.push(file.display_path.to_owned());
        }
        engine.storage().delete_app_metadata(&key).await?;
        if result == RemovalOutcome::Restored {
            return Err(EngineError::UnsafePath(format!(
                "upload source '{}' changed after upload; refusing to remove it",
                file.display_path.display()
            )));
        }
    }
    Ok(())
}

async fn acquire_lock(
    engine: &EngineHandle,
    cancel: &CancelToken,
) -> Result<std::fs::File, EngineError> {
    let dir = &engine.config().app.data_dir;
    tdl_storage::ensure_secure_dir(dir)?;
    let path = dir.join("upload-rm.lock");
    let file = tdl_storage::open_secure_rw(&path)?;
    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                tokio::select! {
                    () = cancel.cancelled() => return Err(EngineError::Canceled),
                    () = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
                }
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
    cancel: &CancelToken,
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
    let remove = || {
        let meta = std::fs::symlink_metadata(quarantine)
            .map_err(|e| EngineError::from_io_with_path(quarantine.display().to_string(), e))?;
        if !meta.is_file() || !identity.matches(quarantine, &meta, cancel)? {
            return Ok(false);
        }
        remove_quarantined(quarantine)?;
        Ok(true)
    };
    match remove() {
        Ok(true) => Ok(RemovalOutcome::Removed),
        Ok(false) => {
            restore_source(quarantine, source)?;
            Ok(RemovalOutcome::Restored)
        }
        Err(err) => Err(restore_after_error(source, quarantine, err)),
    }
}

fn restore_after_error(source: &Path, quarantine: &Path, err: EngineError) -> EngineError {
    match restore_source(quarantine, source) {
        Ok(()) => err,
        Err(restore) => EngineError::Io(format!(
            "{err}; restoring '{}' from '{}' also failed: {restore}",
            source.display(),
            quarantine.display()
        )),
    }
}

fn remove_quarantined(path: &Path) -> Result<(), EngineError> {
    #[cfg(windows)]
    clear_windows_readonly(path)?;
    std::fs::remove_file(path)
        .map_err(|e| EngineError::from_io_with_path(path.display().to_string(), e))
}

/// Returns whether this call deleted the file.
fn recover_entry(
    source: &Path,
    quarantine: &Path,
    identity: &FileIdentity,
    cancel: &CancelToken,
) -> Result<bool, EngineError> {
    if let Some(meta) = entry_metadata(quarantine)? {
        if meta.file_type().is_symlink() {
            return Err(EngineError::UnsafePath(format!(
                "refusing to recover symlink quarantine '{}'",
                quarantine.display()
            )));
        }
        if meta.is_file()
            && identity
                .matches(quarantine, &meta, cancel)
                .map_err(|err| restore_after_error(source, quarantine, err))?
        {
            remove_quarantined(quarantine)?;
            return Ok(true);
        }
        if meta.is_file() && meta.len() == 0 && identity.size > 0 {
            // The no-replace fallback reserved this name before moving the source.
            remove_quarantined(quarantine)?;
        } else if entry_metadata(source)?.is_some() {
            return Err(EngineError::UnsafePath(format!(
                "upload source '{}' and changed quarantine '{}' both exist; manual recovery required",
                source.display(),
                quarantine.display()
            )));
        } else {
            restore_source(quarantine, source)?;
            return Ok(false);
        }
    }

    let Some(meta) = entry_metadata(source)? else {
        // A disk that is not mounted must not look like a finished removal.
        std::fs::metadata(parent_dir(source))?;
        return Ok(false);
    };
    // Interrupted before the rename, with or without a reserved placeholder.
    Ok(meta.is_file()
        && identity.matches(source, &meta, cancel)?
        && execute_removal(source, quarantine, identity, cancel)? == RemovalOutcome::Removed)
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
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "Windows requires clearing the read-only attribute before deletion"
        )]
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions)
            .map_err(|e| EngineError::from_io_with_path(path.display().to_string(), e))?;
    }
    Ok(())
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn quarantine_path(source: &Path) -> PathBuf {
    parent_dir(source).join(format!(
        ".tdln-rm-{}.tmp",
        TransferId::new().as_uuid().simple()
    ))
}

fn rename_source(source: &Path, quarantine: &Path) -> std::io::Result<()> {
    match rename_noreplace(source, quarantine) {
        Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
            // Reserve the fallback name only after the journal is durable. If the placeholder
            // cannot be removed again, the error keeps the journal.
            rename_over_placeholder(source, quarantine)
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

fn entry_metadata(path: &Path) -> Result<Option<std::fs::Metadata>, EngineError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(EngineError::from_io_with_path(
            path.display().to_string(),
            err,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::super::discover::{DiscoveredFile, collect_upload_files};
    use super::*;
    use crate::services::ExtensionFilter;

    fn discover(path: &Path) -> DiscoveredFile {
        let mut file = collect_upload_files(&[path.to_path_buf()], &ExtensionFilter::All)
            .expect("discover")
            .pop()
            .expect("file");
        file.identity
            .fingerprint(&file.canon_path, None, None)
            .expect("fingerprint");
        file
    }

    #[test]
    fn a_gone_file_matches_as_the_platform_compares_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let gone = [root.join("sub").join("a.bin")];
        std::fs::create_dir(root.join("sub")).expect("create dir");
        assert!(held_gone(&root.join("sub"), &gone));
        assert!(!held_gone(&root.join("sub").join("b.bin"), &gone));
        assert_eq!(
            held_gone(&root.join("sub").join("A.BIN"), &gone),
            cfg!(any(target_os = "macos", windows))
        );
    }

    #[test]
    fn recursive_upload_ignores_the_actual_quarantine_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let quarantine = quarantine_path(&dir.path().join("source.bin"));
        std::fs::write(&quarantine, b"pending removal").expect("write");
        let ordinary = dir.path().join("regular.tmp");
        std::fs::write(&ordinary, b"ordinary").expect("write");
        let files = collect_upload_files(&[dir.path().to_owned()], &ExtensionFilter::All)
            .expect("discover");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, ordinary);
        assert_eq!(discover(&quarantine).path, quarantine);
    }

    #[test]
    fn an_interrupted_identity_read_is_not_a_confirmed_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("source.bin");
        std::fs::write(&path, b"confirmed").expect("write");
        let file = discover(&path);
        let meta = std::fs::metadata(&path).expect("stat");
        std::fs::rename(&path, dir.path().join("moved.bin")).expect("move after stat");
        assert!(
            file.identity
                .matches(&path, &meta, &CancelToken::new())
                .is_err()
        );
    }

    #[test]
    fn removal_deletes_the_confirmed_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        let file = discover(&source);
        assert_eq!(
            execute_removal(&source, &quarantine, &file.identity, &CancelToken::new())
                .expect("remove"),
            RemovalOutcome::Removed
        );
        assert!(!source.exists() && !quarantine.exists());
    }

    #[test]
    fn canceling_the_check_puts_the_source_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        let file = discover(&source);
        let cancel = CancelToken::new();
        cancel.cancel();
        assert!(matches!(
            execute_removal(&source, &quarantine, &file.identity, &cancel),
            Err(EngineError::Canceled)
        ));
        assert_eq!(std::fs::read(&source).expect("source"), b"original");

        std::fs::rename(&source, &quarantine).expect("simulate interrupted removal");
        assert!(matches!(
            recover_entry(&source, &quarantine, &file.identity, &cancel),
            Err(EngineError::Canceled)
        ));
        assert_eq!(std::fs::read(&source).expect("source"), b"original");
        assert!(!quarantine.exists());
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
            execute_removal(&source, &quarantine, &file.identity, &CancelToken::new())
                .expect("restore"),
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
            execute_removal(&source, &quarantine, &file.identity, &CancelToken::new())
                .expect("restore"),
            RemovalOutcome::Restored
        );
        assert_eq!(std::fs::read(&source).expect("read source"), b"other");
        assert!(!quarantine.exists());
    }

    #[test]
    fn cleanup_failure_restores_bytes_without_overwriting_a_new_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&quarantine, b"original").expect("quarantine");
        std::fs::write(&source, b"replacement").expect("new source");
        let rollback =
            || restore_after_error(&source, &quarantine, EngineError::Io("read failed".into()));
        let message = rollback().to_string();
        assert!(message.contains("read failed") && message.contains("also failed"));
        assert_eq!(std::fs::read(&source).expect("new source"), b"replacement");
        assert_eq!(std::fs::read(&quarantine).expect("old source"), b"original");

        std::fs::remove_file(&source).expect("free original name");
        assert!(matches!(rollback(), EngineError::Io(msg) if msg == "read failed"));
        assert_eq!(std::fs::read(&source).expect("restored"), b"original");
        assert!(!quarantine.exists());
    }

    #[test]
    fn recovery_completes_a_journal_written_before_rename() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        let file = discover(&source);
        assert!(
            recover_entry(&source, &quarantine, &file.identity, &CancelToken::new())
                .expect("recover")
        );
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
        recover_entry(&source, &quarantine, &file.identity, &CancelToken::new()).expect("recover");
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
        assert!(
            !recover_entry(&source, &quarantine, &file.identity, &CancelToken::new())
                .expect("recover")
        );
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
            recover_entry(&source, &q, &legacy, &CancelToken::new()).expect("recover");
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
        assert!(
            recover_entry(&source, &quarantine, &file.identity, &CancelToken::new())
                .expect("recover")
        );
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
            execute_removal(&source, &quarantine, &file.identity, &CancelToken::new())
                .expect("remove"),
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
            &CancelToken::new(),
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
        recover_entry(&source, &quarantine, &file.identity, &CancelToken::new()).expect("recover");
        assert_eq!(std::fs::read(&source).expect("read source"), b"replacement");
        assert!(!quarantine.exists());
    }
}
