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
        let locks = acquire_shared_transfer_locks(
            transfer_lock_path(self.storage(), self.config()),
            account_lock_path(self.storage(), self.config(), namespace),
            cancel,
        )
        .await?;
        self.ensure_current_session().await?;
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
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

/// A short-lived lock for one destination or upload batch. Unlike the global
/// and account locks, these would otherwise grow with every transferred file.
#[derive(Debug)]
pub(crate) struct ItemLock {
    file: std::fs::File,
    path: PathBuf,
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

fn try_lock_item_file(path: &Path, file: std::fs::File) -> Result<Option<ItemLock>, EngineError> {
    match file.try_lock() {
        Ok(()) if is_current_lock(&file, path)? => Ok(Some(ItemLock {
            file,
            path: path.to_owned(),
        })),
        Ok(()) | Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(err) => Err(EngineError::from_io_with_path(
            path.display().to_string(),
            err.into(),
        )),
    }
}

pub(crate) fn try_item_lock(path: &Path) -> Result<Option<ItemLock>, EngineError> {
    #[cfg(windows)]
    return retry_pending_delete(|| try_item_lock_once(path));
    #[cfg(not(windows))]
    try_item_lock_once(path)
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

fn try_item_lock_once(path: &Path) -> Result<Option<ItemLock>, EngineError> {
    // A previous owner can unlink between open and path verification.
    let Some(file) = tdl_storage::try_open_secure_rw(path)? else {
        return Ok(None);
    };
    try_lock_item_file(path, file)
}

pub(crate) async fn acquire_item_lock(
    path: &Path,
    cancel: &CancelToken,
) -> Result<ItemLock, EngineError> {
    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let name = path.to_owned();
        if let Some(guard) = tokio::task::spawn_blocking(move || try_item_lock(&name))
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

enum SharedLockAttempt {
    Acquired(TransferLockGuard),
    WouldBlock(std::fs::File),
}

fn try_lock_shared_file(
    path: &Path,
    file: std::fs::File,
) -> Result<SharedLockAttempt, EngineError> {
    match file.try_lock_shared() {
        Ok(()) => Ok(SharedLockAttempt::Acquired(TransferLockGuard {
            _file: file,
        })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(SharedLockAttempt::WouldBlock(file)),
        Err(std::fs::TryLockError::Error(e)) => Err(EngineError::from_io_with_path(
            path.display().to_string(),
            e,
        )),
    }
}

enum FastLockPairOutcome {
    Both {
        global: Option<TransferLockGuard>,
        account: Option<TransferLockGuard>,
    },
    GlobalContended {
        global_file: std::fs::File,
    },
    AccountContended {
        global: Option<TransferLockGuard>,
        account_file: std::fs::File,
    },
}

/// A blocking job can finish after cancellation, even on an uncontended
/// path. Drop its result (including any guards) before reporting cancellation.
async fn shared_lock_attempt<T: Send + 'static>(
    cancel: &CancelToken,
    operation: impl FnOnce() -> Result<T, EngineError> + Send + 'static,
) -> Result<T, EngineError> {
    let outcome = tokio::task::spawn_blocking(operation)
        .await
        .map_err(|e| EngineError::Io(format!("transfer shared lock task panicked: {e}")))?;
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    outcome
}

async fn wait_for_shared_transfer_lock(
    mut file: std::fs::File,
    lock_path: PathBuf,
    cancel: &CancelToken,
) -> Result<TransferLockGuard, EngineError> {
    loop {
        tokio::select! {
            () = cancel.cancelled() => return Err(EngineError::Canceled),
            () = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let p = lock_path.clone();
        match shared_lock_attempt(cancel, move || try_lock_shared_file(&p, file)).await? {
            SharedLockAttempt::Acquired(guard) => return Ok(guard),
            SharedLockAttempt::WouldBlock(returned_file) => {
                file = returned_file;
            }
        }
    }
}

async fn acquire_shared_transfer_lock(
    lock_path: Option<PathBuf>,
    cancel: &CancelToken,
) -> Result<Option<TransferLockGuard>, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let Some(lock_path) = lock_path else {
        return Ok(None);
    };
    let p = lock_path.clone();
    match shared_lock_attempt(cancel, move || {
        let file = open_transfer_lock_file(&p)?;
        try_lock_shared_file(&p, file)
    })
    .await?
    {
        SharedLockAttempt::Acquired(guard) => Ok(Some(guard)),
        SharedLockAttempt::WouldBlock(file) => Ok(Some(
            wait_for_shared_transfer_lock(file, lock_path, cancel).await?,
        )),
    }
}

fn try_lock_shared_pair(
    global_path: Option<&Path>,
    account_path: Option<&Path>,
) -> Result<FastLockPairOutcome, EngineError> {
    let global = match global_path {
        Some(path) => {
            let file = open_transfer_lock_file(path)?;
            match try_lock_shared_file(path, file)? {
                SharedLockAttempt::Acquired(guard) => Some(guard),
                SharedLockAttempt::WouldBlock(global_file) => {
                    return Ok(FastLockPairOutcome::GlobalContended { global_file });
                }
            }
        }
        None => None,
    };
    let account = match account_path {
        Some(path) => {
            let file = open_transfer_lock_file(path)?;
            match try_lock_shared_file(path, file)? {
                SharedLockAttempt::Acquired(guard) => Some(guard),
                SharedLockAttempt::WouldBlock(account_file) => {
                    return Ok(FastLockPairOutcome::AccountContended {
                        global,
                        account_file,
                    });
                }
            }
        }
        None => None,
    };
    Ok(FastLockPairOutcome::Both { global, account })
}

async fn acquire_shared_transfer_locks(
    global_path: Option<PathBuf>,
    account_path: Option<PathBuf>,
    cancel: &CancelToken,
) -> Result<TransferLocks, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    if global_path.is_none() && account_path.is_none() {
        return Ok(TransferLocks {
            _global: None,
            _account: None,
        });
    }
    let gp = global_path.clone();
    let ap = account_path.clone();
    match shared_lock_attempt(cancel, move || {
        try_lock_shared_pair(gp.as_deref(), ap.as_deref())
    })
    .await?
    {
        FastLockPairOutcome::Both { global, account } => Ok(TransferLocks {
            _global: global,
            _account: account,
        }),
        FastLockPairOutcome::GlobalContended { global_file } => {
            let global_path = global_path.expect("global_path is Some when global is contended");
            let global = wait_for_shared_transfer_lock(global_file, global_path, cancel).await?;
            let account = acquire_shared_transfer_lock(account_path, cancel).await?;
            Ok(TransferLocks {
                _global: Some(global),
                _account: account,
            })
        }
        FastLockPairOutcome::AccountContended {
            global,
            account_file,
        } => {
            let account_path =
                account_path.expect("account_path is Some when account is contended");
            let account = wait_for_shared_transfer_lock(account_file, account_path, cancel).await?;
            Ok(TransferLocks {
                _global: global,
                _account: Some(account),
            })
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
        assert!(try_lock_item_file(&path, stale).expect("stale").is_none());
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

    #[tokio::test]
    async fn acquire_shared_transfer_locks_succeeds_uncontended_and_for_in_memory() {
        let cancel = CancelToken::new();
        let mem = acquire_shared_transfer_locks(None, None, &cancel)
            .await
            .expect("in-memory locks");
        assert!(mem._global.is_none());
        assert!(mem._account.is_none());

        let tmp = tempfile::tempdir().expect("tempdir");
        let global_path = tmp.path().join("tdln.transfer.lock");
        let account_path = tmp.path().join("tdln.transfer.64656661756c74.lock");

        let locks = acquire_shared_transfer_locks(
            Some(global_path.clone()),
            Some(account_path.clone()),
            &cancel,
        )
        .await
        .expect("uncontended shared locks");

        assert!(matches!(
            try_exclusive_transfer_lock(Some(global_path.clone()))
                .await
                .expect("try global"),
            ExclusiveTransferLock::Contended
        ));
        assert!(matches!(
            try_exclusive_transfer_lock(Some(account_path.clone()))
                .await
                .expect("try account"),
            ExclusiveTransferLock::Contended
        ));

        drop(locks);

        assert!(matches!(
            try_exclusive_transfer_lock(Some(global_path))
                .await
                .expect("try global after drop"),
            ExclusiveTransferLock::Acquired(Some(_))
        ));
        assert!(matches!(
            try_exclusive_transfer_lock(Some(account_path))
                .await
                .expect("try account after drop"),
            ExclusiveTransferLock::Acquired(Some(_))
        ));
    }

    #[tokio::test]
    async fn acquire_shared_transfer_locks_waits_when_global_contended_and_cancels() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let global_path = tmp.path().join("tdln.transfer.lock");
        let account_path = tmp.path().join("tdln.transfer.64656661756c74.lock");

        let exclusive_global = match try_exclusive_transfer_lock(Some(global_path.clone()))
            .await
            .expect("acquire exclusive global")
        {
            ExclusiveTransferLock::Acquired(Some(guard)) => guard,
            _ => panic!("expected exclusive global lock"),
        };

        // Cancellation while waiting on global lock returns Canceled.
        let cancel = CancelToken::new();
        let cancel_clone = cancel.clone();
        let gp = global_path.clone();
        let ap = account_path.clone();
        let waiter = tokio::spawn(async move {
            acquire_shared_transfer_locks(Some(gp), Some(ap), &cancel_clone).await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel.cancel();
        let err = waiter
            .await
            .expect("join")
            .expect_err("must cancel while global contended");
        assert!(matches!(err, EngineError::Canceled), "got {err:?}");

        // Releasing the exclusive global lock allows the waiter to acquire both locks.
        let cancel2 = CancelToken::new();
        let gp2 = global_path.clone();
        let ap2 = account_path.clone();
        let waiter2 = tokio::spawn(async move {
            acquire_shared_transfer_locks(Some(gp2), Some(ap2), &cancel2).await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        drop(exclusive_global);
        let locks = waiter2
            .await
            .expect("join")
            .expect("locks acquired after release");
        assert!(matches!(
            try_exclusive_transfer_lock(Some(global_path))
                .await
                .expect("try global"),
            ExclusiveTransferLock::Contended
        ));
        assert!(matches!(
            try_exclusive_transfer_lock(Some(account_path))
                .await
                .expect("try account"),
            ExclusiveTransferLock::Contended
        ));
        drop(locks);
    }

    async fn wait_for_global_lock(global_path: &Path) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if matches!(
                try_exclusive_transfer_lock(Some(global_path.to_owned()))
                    .await
                    .expect("probe global"),
                ExclusiveTransferLock::Contended
            ) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "global lock should be held while waiting on account lock"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[test]
    fn canceled_queued_lock_attempt_drops_single_and_paired_guards() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let dir = tempfile::tempdir().expect("tempdir");
            let global = dir.path().join("global.lock");
            let account = dir.path().join("account.lock");
            for pair in [false, true] {
                // Occupy the only blocking thread and poll once to enqueue the
                // acquisition. Cancellation now deterministically wins the race.
                let (release, wait) = std::sync::mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || wait.recv().expect("release"));
                let cancel = CancelToken::new();
                let mut acquisition = std::pin::pin!(async {
                    if pair {
                        acquire_shared_transfer_locks(
                            Some(global.clone()),
                            Some(account.clone()),
                            &cancel,
                        )
                        .await
                        .map(drop)
                    } else {
                        acquire_shared_transfer_lock(Some(global.clone()), &cancel)
                            .await
                            .map(drop)
                    }
                });
                std::future::poll_fn(|cx| {
                    assert!(acquisition.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                cancel.cancel();
                release.send(()).expect("release");
                blocker.await.expect("join");
                assert!(matches!(acquisition.await, Err(EngineError::Canceled)));
                for path in [&global, &account] {
                    assert!(matches!(
                        try_exclusive_transfer_lock(Some(path.to_owned()))
                            .await
                            .expect("probe"),
                        ExclusiveTransferLock::Acquired(Some(_))
                    ));
                }
            }
        });
    }

    #[tokio::test]
    async fn acquire_shared_transfer_locks_keeps_global_held_while_account_contended() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let global_path = tmp.path().join("tdln.transfer.lock");
        let account_path = tmp.path().join("tdln.transfer.64656661756c74.lock");

        let exclusive_account = match try_exclusive_transfer_lock(Some(account_path.clone()))
            .await
            .expect("acquire exclusive account")
        {
            ExclusiveTransferLock::Acquired(Some(guard)) => guard,
            _ => panic!("expected exclusive account lock"),
        };

        let cancel = CancelToken::new();
        let cancel_clone = cancel.clone();
        let gp = global_path.clone();
        let ap = account_path.clone();
        let waiter = tokio::spawn(async move {
            acquire_shared_transfer_locks(Some(gp), Some(ap), &cancel_clone).await
        });

        wait_for_global_lock(&global_path).await;

        // Cancelling releases the held global lock.
        cancel.cancel();
        let err = waiter
            .await
            .expect("join")
            .expect_err("must cancel while account contended");
        assert!(matches!(err, EngineError::Canceled), "got {err:?}");
        assert!(matches!(
            try_exclusive_transfer_lock(Some(global_path.clone()))
                .await
                .expect("global released after cancel"),
            ExclusiveTransferLock::Acquired(Some(_))
        ));

        // Now verify normal acquisition after exclusive account lock is released.
        let cancel2 = CancelToken::new();
        let gp2 = global_path.clone();
        let ap2 = account_path.clone();
        let waiter2 = tokio::spawn(async move {
            acquire_shared_transfer_locks(Some(gp2), Some(ap2), &cancel2).await
        });
        wait_for_global_lock(&global_path).await;
        drop(exclusive_account);
        let locks = waiter2
            .await
            .expect("join")
            .expect("locks acquired after account release");
        assert!(matches!(
            try_exclusive_transfer_lock(Some(account_path))
                .await
                .expect("account held"),
            ExclusiveTransferLock::Contended
        ));
        drop(locks);
    }
}
