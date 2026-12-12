use std::path::{Path, PathBuf};
use std::time::Duration;

use tdl_storage::StorageHandle;

use crate::CancelToken;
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

pub(crate) enum ExclusiveTransferLock {
    /// Lock acquired (or skipped for in-memory `:memory:` storage).
    Acquired(Option<TransferLockGuard>),
    /// Another process holds a shared or exclusive transfer lock.
    Contended,
}

#[derive(Debug)]
pub(crate) struct TransferLocks {
    _global: Option<TransferLockGuard>,
    _account: Option<TransferLockGuard>,
}

pub(crate) fn account_lock_path(
    storage: &StorageHandle,
    config: &EngineConfig,
    namespace: &tdl_core::Namespace,
) -> Option<PathBuf> {
    let base = transfer_lock_path(storage, config)?;
    // Keep names distinct on case-insensitive filesystems.
    let id = tdl_protocol::encode_hex_lower(namespace.as_str().as_bytes());
    Some(base.with_file_name(format!("tdln.transfer.{id}.lock")))
}

impl crate::EngineHandle {
    /// Recovery excludes all transfers. Logout only excludes those for its own account.
    pub(crate) async fn acquire_transfer_locks(
        &self,
        namespace: &tdl_core::Namespace,
        cancel: &CancelToken,
    ) -> Result<TransferLocks, EngineError> {
        let locks = TransferLocks {
            _global: acquire_shared_transfer_lock(
                transfer_lock_path(self.storage(), self.config()),
                cancel,
            )
            .await?,
            _account: acquire_shared_transfer_lock(
                account_lock_path(self.storage(), self.config(), namespace),
                cancel,
            )
            .await?,
        };
        self.ensure_current_session().await?;
        Ok(locks)
    }
}

pub(crate) fn transfer_lock_path(
    storage: &StorageHandle,
    config: &EngineConfig,
) -> Option<PathBuf> {
    let db_path = storage.db_path();
    if db_path.as_os_str() == ":memory:" {
        return None;
    }
    if db_path.as_os_str().is_empty() {
        Some(config.app.data_dir.join("tdln.transfer.lock"))
    } else {
        Some(db_path.with_file_name("tdln.transfer.lock"))
    }
}

fn open_transfer_lock_file(lock_path: &Path) -> Result<std::fs::File, EngineError> {
    Ok(tdl_storage::open_secure_rw(lock_path)?)
}

pub(crate) async fn acquire_shared_transfer_lock(
    lock_path: Option<PathBuf>,
    cancel: &CancelToken,
) -> Result<Option<TransferLockGuard>, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let Some(lock_path) = lock_path else {
        return Ok(None);
    };
    let mut file = {
        let p = lock_path.clone();
        tokio::task::spawn_blocking(move || open_transfer_lock_file(&p))
            .await
            .map_err(|e| EngineError::Io(format!("transfer shared lock open panicked: {e}")))??
    };
    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let p = lock_path.clone();
        match tokio::task::spawn_blocking(move || match file.try_lock_shared() {
            Ok(()) => Ok(Ok(TransferLockGuard { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(Err(file)),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(EngineError::from_io_with_path(p.display().to_string(), e))
            }
        })
        .await
        .map_err(|e| EngineError::Io(format!("transfer shared lock task panicked: {e}")))??
        {
            Ok(guard) => return Ok(Some(guard)),
            Err(returned_file) => {
                file = returned_file;
                tokio::select! {
                    () = cancel.cancelled() => return Err(EngineError::Canceled),
                    () = tokio::time::sleep(Duration::from_millis(25)) => {}
                }
            }
        }
    }
}

pub(crate) async fn try_exclusive_transfer_lock(
    lock_path: Option<PathBuf>,
) -> Result<ExclusiveTransferLock, EngineError> {
    let Some(lock_path) = lock_path else {
        return Ok(ExclusiveTransferLock::Acquired(None));
    };
    tokio::task::spawn_blocking(move || {
        let file = open_transfer_lock_file(&lock_path)?;
        match file.try_lock() {
            Ok(()) => Ok(ExclusiveTransferLock::Acquired(Some(TransferLockGuard {
                _file: file,
            }))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(ExclusiveTransferLock::Contended),
            Err(std::fs::TryLockError::Error(e)) => Err(EngineError::from_io_with_path(
                lock_path.display().to_string(),
                e,
            )),
        }
    })
    .await
    .map_err(|e| EngineError::Io(format!("transfer exclusive lock task panicked: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_transfer_lock_file_creates_regular_file_and_rejects_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let lock_path = tmp.path().join("tdln.transfer.lock");
        let file = open_transfer_lock_file(&lock_path).expect("open regular lock file");
        let meta = file.metadata().expect("metadata");
        assert!(meta.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);

            let victim = tmp.path().join("victim");
            std::fs::write(&victim, b"keep").expect("write victim");
            std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644))
                .expect("chmod victim");
            let sym_lock = tmp.path().join("sym.lock");
            std::os::unix::fs::symlink(&victim, &sym_lock).expect("symlink");

            let err = open_transfer_lock_file(&sym_lock).expect_err("must reject symlink");
            assert!(matches!(err, EngineError::UnsafePath(_)), "got {err:?}");
            let victim_mode = std::fs::metadata(&victim)
                .expect("victim meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(victim_mode, 0o644, "must not chmod symlink target");
        }
    }
}
