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
        self.validate_transfer_namespace(namespace)?;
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

#[derive(Debug, Clone, Copy)]
pub(crate) enum ItemLockMode {
    Exclusive,
    Shared,
}

/// A short-lived lock for one destination or upload batch. Unlike the global
/// and account locks, these would otherwise grow with every transferred file.
#[derive(Debug)]
pub(crate) struct ItemLock {
    file: std::fs::File,
    path: PathBuf,
    mode: ItemLockMode,
}

fn is_current_lock(file: &std::fs::File, path: &Path) -> std::io::Result<bool> {
    let named = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let opened = file.metadata()?;
        Ok((opened.dev(), opened.ino()) == (named.dev(), named.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if named.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(false);
        }
        Ok(same_file::Handle::from_file(file.try_clone()?)? == same_file::Handle::from_path(path)?)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, named);
        Ok(true)
    }
}

impl Drop for ItemLock {
    fn drop(&mut self) {
        // Only the last reader can retire the name. If another holder wins
        // the race after unlock, it takes responsibility for cleanup.
        if matches!(self.mode, ItemLockMode::Shared)
            && (self.file.unlock().is_err() || self.file.try_lock().is_err())
        {
            return;
        }
        // Unlink under the exclusive lock. A process that opened the old
        // file must verify its identity after locking, before doing any work.
        if cfg!(any(unix, windows))
            && self.file.metadata().is_ok_and(|m| m.len() == 0)
            && is_current_lock(&self.file, &self.path).unwrap_or(false)
        {
            let _ = std::fs::remove_file(&self.path);
        }
        let _ = self.file.unlock();
    }
}

fn try_lock_item_file(
    path: &Path,
    file: std::fs::File,
    mode: ItemLockMode,
) -> Result<Option<ItemLock>, EngineError> {
    let result = match mode {
        ItemLockMode::Exclusive => file.try_lock(),
        ItemLockMode::Shared => file.try_lock_shared(),
    };
    match result {
        Ok(()) if is_current_lock(&file, path)? => Ok(Some(ItemLock {
            file,
            path: path.to_owned(),
            mode,
        })),
        Ok(()) | Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(err) => Err(EngineError::from_io_with_path(
            path.display().to_string(),
            err.into(),
        )),
    }
}

pub(crate) fn try_item_lock(path: &Path) -> Result<Option<ItemLock>, EngineError> {
    try_item_lock_as(path, ItemLockMode::Exclusive)
}

fn try_item_lock_as(path: &Path, mode: ItemLockMode) -> Result<Option<ItemLock>, EngineError> {
    let attempt = || {
        // A previous owner can unlink between open and path verification.
        let Some(file) = tdl_storage::try_open_secure_rw(path)? else {
            return Ok(None);
        };
        try_lock_item_file(path, file, mode)
    };
    #[cfg(windows)]
    return retry_pending_delete(attempt);
    #[cfg(not(windows))]
    attempt()
}

// Windows can refuse a new open until the last handle to the previous lock
// closes. Retry the entire operation so we release our own handles first.
#[cfg(any(windows, test))]
fn retry_pending_delete<T>(
    mut attempt: impl FnMut() -> Result<T, EngineError>,
) -> Result<T, EngineError> {
    for delay in [1, 2, 4, 8, 16, 32, 64] {
        match attempt() {
            Err(EngineError::Io(_) | EngineError::PermissionDenied(_)) => {
                std::thread::sleep(Duration::from_millis(delay));
            }
            result => return result,
        }
    }
    attempt()
}

pub(crate) async fn acquire_item_lock(
    path: &Path,
    mode: ItemLockMode,
    cancel: &CancelToken,
) -> Result<ItemLock, EngineError> {
    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let name = path.to_owned();
        if let Some(guard) = tokio::task::spawn_blocking(move || try_item_lock_as(&name, mode))
            .await
            .map_err(|e| EngineError::Io(format!("item lock task panicked: {e}")))??
        {
            return Ok(guard);
        }
        tokio::select! {
            () = cancel.cancelled() => return Err(EngineError::Canceled),
            () = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }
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
    fn pending_deletion_retries_are_bounded_and_preserve_real_errors() {
        let mut attempts = 0;
        let result = retry_pending_delete(|| {
            attempts += 1;
            match attempts {
                1 => Err(EngineError::Io("pending delete".into())),
                2 => Err(EngineError::PermissionDenied("pending delete".into())),
                _ => Ok(42),
            }
        });
        assert_eq!(result.expect("lock reopened"), 42);
        let mut attempts = 0;
        let result = retry_pending_delete(|| {
            attempts += 1;
            Err::<(), _>(EngineError::PermissionDenied("denied".into()))
        });
        assert!(matches!(result, Err(EngineError::PermissionDenied(_))));
        assert_eq!(attempts, 8);
    }

    #[cfg(unix)]
    #[test]
    fn a_waiter_on_a_retired_lock_cannot_claim_the_replacement() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("item.lock");
        let first = try_item_lock(&path).expect("open").expect("first");
        let stale = open_transfer_lock_file(&path).expect("open waiter");
        drop(first);
        let second = try_item_lock(&path).expect("reopen").expect("second");
        assert!(
            try_lock_item_file(&path, stale, ItemLockMode::Exclusive)
                .expect("stale")
                .is_none()
        );
        assert!(try_item_lock(&path).expect("third").is_none());
        drop(second);
        assert!(!path.exists());
    }

    #[test]
    fn contending_item_locks_do_not_overlap_or_leave_idle_files() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("batch.lock");
        let inside = AtomicBool::new(false);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        std::thread::scope(|threads| {
            for _ in 0..6 {
                threads.spawn(|| {
                    for _ in 0..16 {
                        let _lock = loop {
                            assert!(std::time::Instant::now() < deadline);
                            if let Some(guard) = try_item_lock(&path).expect("try lock") {
                                break guard;
                            }
                            std::thread::sleep(Duration::from_millis(1));
                        };
                        assert!(!inside.swap(true, Ordering::SeqCst));
                        std::thread::yield_now();
                        inside.store(false, Ordering::SeqCst);
                    }
                });
            }
        });
        assert!(!path.exists());
    }

    #[test]
    fn shared_item_lock_stays_named_until_the_last_reader_leaves() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("album.lock");
        let read = || {
            try_item_lock_as(&path, ItemLockMode::Shared)
                .expect("open")
                .expect("shared lock")
        };
        let first = read();
        let second = read();
        drop(first);
        assert!(try_item_lock(&path).expect("exclusive lock").is_none());
        drop(second);
        assert!(!path.exists());
    }

    #[test]
    fn item_lock_never_removes_nonempty_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("item.lock");
        std::fs::write(&path, b"keep").expect("existing data");
        let lock = try_item_lock(&path).expect("open").expect("lock");
        drop(lock);
        assert_eq!(std::fs::read(path).expect("read"), b"keep");
    }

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
