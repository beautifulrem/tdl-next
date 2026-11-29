use std::path::{Path, PathBuf};

use tdl_storage::StorageHandle;

use crate::config::EngineConfig;
use crate::error::EngineError;

#[derive(Debug)]
pub(crate) struct TransferLockGuard {
    _file: std::fs::File,
}

impl Drop for TransferLockGuard {
    fn drop(&mut self) {
        // Explicitly release `flock` (`LOCK_UN`) before closing the FD so a concurrent `fork()`
        // in another thread (prior to `execve` `O_CLOEXEC`) never prolongs the kernel file lock.
        let _ = self._file.unlock();
    }
}

pub(crate) fn transfer_lock_path(storage: &StorageHandle, config: &EngineConfig) -> PathBuf {
    let db_path = storage.db_path();
    if db_path.as_os_str() != ":memory:"
        && db_path.parent().is_some_and(|p| !p.as_os_str().is_empty())
    {
        db_path.with_file_name("tdln.transfer.lock")
    } else {
        config.app.data_dir.join("tdln.transfer.lock")
    }
}

fn open_transfer_lock_file(lock_path: &Path) -> Result<std::fs::File, EngineError> {
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| EngineError::from_io_with_path(parent.display().to_string(), e))?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(lock_path)
        && (meta.file_type().is_symlink() || meta.is_dir())
    {
        return Err(EngineError::UnsafePath(format!(
            "transfer lock path '{}' must not be a symlink or directory",
            lock_path.display()
        )));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let file = opts
        .open(lock_path)
        .map_err(|e| EngineError::from_io_with_path(lock_path.display().to_string(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(lock_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

pub(crate) async fn acquire_shared_transfer_lock(
    lock_path: PathBuf,
) -> Result<TransferLockGuard, EngineError> {
    tokio::task::spawn_blocking(move || {
        let file = open_transfer_lock_file(&lock_path)?;
        file.lock_shared()
            .map_err(|e| EngineError::from_io_with_path(lock_path.display().to_string(), e))?;
        Ok(TransferLockGuard { _file: file })
    })
    .await
    .map_err(|e| EngineError::Io(format!("transfer shared lock task panicked: {e}")))?
}

pub(crate) async fn try_exclusive_transfer_lock(
    lock_path: PathBuf,
) -> Result<Option<TransferLockGuard>, EngineError> {
    tokio::task::spawn_blocking(move || {
        let file = open_transfer_lock_file(&lock_path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(TransferLockGuard { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(EngineError::from_io_with_path(
                lock_path.display().to_string(),
                e,
            )),
        }
    })
    .await
    .map_err(|e| EngineError::Io(format!("transfer exclusive lock task panicked: {e}")))?
}
