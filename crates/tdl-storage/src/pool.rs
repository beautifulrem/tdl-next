use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::error::StorageError;
use crate::migrations::open_reader_connection;

#[derive(Debug)]
struct PoolState {
    idle: Vec<Connection>,
    active: usize,
    closed: bool,
}

struct ActiveReaderGuard<'a> {
    state: &'a Mutex<PoolState>,
    drained: &'a Notify,
}

impl Drop for ActiveReaderGuard<'_> {
    fn drop(&mut self) {
        let notify = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.active = guard.active.saturating_sub(1);
            guard.closed && guard.active == 0
        };
        if notify {
            self.drained.notify_waiters();
        }
    }
}

/// Concurrent read-only WAL connection pool (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`).
#[derive(Debug)]
pub(crate) struct WalReadPool {
    db_path: PathBuf,
    lock_cancel: Option<CancellationToken>,
    max_conns: usize,
    /// Bounds concurrent async `query()` tasks before `spawn_blocking`. Never acquired by
    /// `query_blocking()` so synchronous blocking-thread callers cannot AB-BA deadlock with
    /// async queries awaiting a Tokio blocking thread.
    query_semaphore: Arc<Semaphore>,
    state: Arc<Mutex<PoolState>>,
    drained: Arc<Notify>,
}

impl WalReadPool {
    pub(crate) fn new(
        db_path: PathBuf,
        size: usize,
        lock_cancel: Option<CancellationToken>,
    ) -> Result<Self, StorageError> {
        let max_conns = size.clamp(1, 16);
        let mut conns = Vec::with_capacity(max_conns);
        // Eagerly open one reader connection to validate WAL reader PRAGMAs upfront.
        conns.push(open_reader_connection(&db_path, lock_cancel.as_ref())?);
        Ok(Self {
            db_path,
            lock_cancel,
            max_conns,
            query_semaphore: Arc::new(Semaphore::new(max_conns)),
            state: Arc::new(Mutex::new(PoolState {
                idle: conns,
                active: 0,
                closed: false,
            })),
            drained: Arc::new(Notify::new()),
        })
    }

    fn run_reader_sync<F, T>(
        db_path: &Path,
        lock_cancel: Option<&CancellationToken>,
        state: &Mutex<PoolState>,
        drained: &Notify,
        max_conns: usize,
        f: F,
    ) -> Result<T, StorageError>
    where
        F: FnOnce(&Connection) -> Result<T, StorageError>,
    {
        let conn_opt = {
            let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
            if guard.closed {
                return Err(StorageError::ActorClosed);
            }
            guard.active += 1;
            guard.idle.pop()
        };
        let _active = ActiveReaderGuard { state, drained };
        let conn = match conn_opt {
            Some(c) => c,
            None => open_reader_connection(db_path, lock_cancel)?,
        };

        let res = f(&conn);

        // Never return a reader connection with an open transaction/snapshot to the idle pool,
        // since a pinned WAL read snapshot blocks `PRAGMA wal_checkpoint(TRUNCATE)`.
        let healthy = if !conn.is_autocommit() {
            tracing::warn!("rolling back uncommitted transaction on pooled WAL reader connection");
            conn.execute_batch("ROLLBACK;").is_ok() && conn.is_autocommit()
        } else {
            true
        };

        if healthy && !matches!(res, Err(StorageError::DatabaseCorrupted(_))) {
            let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
            if !guard.closed && guard.idle.len() < max_conns {
                guard.idle.push(conn);
                return res;
            }
        }
        // Close any unpooled handle before `_active` decrements `active` to 0 so `shutdown()`
        // never returns while a reader connection still holds `-wal`/`-shm` open on Windows.
        drop(conn);
        res
    }

    pub(crate) async fn query<F, T>(&self, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(&Connection) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        let permit = self
            .query_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        let db_path = self.db_path.clone();
        let lock_cancel = self.lock_cancel.clone();
        let state = Arc::clone(&self.state);
        let drained = Arc::clone(&self.drained);
        let max_conns = self.max_conns;

        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            Self::run_reader_sync(
                &db_path,
                lock_cancel.as_ref(),
                &state,
                &drained,
                max_conns,
                f,
            )
        })
        .await
        .map_err(|e| StorageError::Sqlite(format!("read task panicked: {e}")))?
    }

    /// Runs `f` directly on the caller's existing blocking thread without touching
    /// `query_semaphore` or spawning nested blocking work, eliminating blocking-pool deadlocks.
    pub(crate) fn query_blocking<F, T>(&self, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(&Connection) -> Result<T, StorageError>,
    {
        Self::run_reader_sync(
            &self.db_path,
            self.lock_cancel.as_ref(),
            &self.state,
            &self.drained,
            self.max_conns,
            f,
        )
    }

    /// Drains all in-flight queries and synchronously closes every pooled reader connection so no
    /// `-wal` / `-shm` file handles outlive the writer connection on Windows.
    pub(crate) async fn shutdown(&self) {
        self.query_semaphore.close();
        let idle_conns = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.closed = true;
            std::mem::take(&mut guard.idle)
        };
        loop {
            let notified = self.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if guard.active == 0 {
                    break;
                }
            }
            notified.await;
        }
        if !idle_conns.is_empty()
            && let Err(err) = tokio::task::spawn_blocking(move || drop(idle_conns)).await
        {
            tracing::warn!(error = %err, "could not join the reader pool shutdown task");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::{is_storage_busy, open_writer_connection};

    #[tokio::test]
    async fn reader_pool_rolls_back_dangling_transaction_before_reuse() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("tdln.sqlite");
        let writer = open_writer_connection(&db_path, 100, None).expect("open writer");
        let pool = WalReadPool::new(db_path, 1, None).expect("open pool");

        pool.query(|conn| {
            conn.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM namespaces;")?;
            assert!(!conn.is_autocommit());
            Ok(())
        })
        .await
        .expect("dangling tx query");

        pool.query(|conn| {
            assert!(
                conn.is_autocommit(),
                "pooled connection must be restored to autocommit"
            );
            Ok(())
        })
        .await
        .expect("reused query");

        let busy_frames: i64 = writer
            .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| r.get(0))
            .expect("checkpoint");
        assert_eq!(busy_frames, 0, "no reader snapshot should block checkpoint");

        assert!(is_storage_busy(&StorageError::Sqlite(
            "database schema is locked".to_string()
        )));
    }

    #[tokio::test]
    async fn shutdown_closes_readers_before_writer_unlinking_wal_sidecars() {
        use crate::fs_sec::sidecar_path;
        use crate::handle::StorageHandle;
        use crate::models::{NamespaceRecord, StorageOptions};
        use tdl_core::Namespace;

        let tmp = tempfile::tempdir().expect("tempdir");
        for round in 0..15i64 {
            let st = StorageHandle::open(StorageOptions::in_data_dir(tmp.path()))
                .await
                .expect("open storage");
            let db_path = st.db_path().to_path_buf();
            let ns = Namespace::new(format!("ns_{round}")).expect("ns");
            st.upsert_namespace_profile(NamespaceRecord::new(ns, "builtin", None, 2, 1000 + round))
                .await
                .expect("write");
            let listed = st.list_namespaces().await.expect("read");
            assert_eq!(listed.len(), (round + 1) as usize);
            let extra_clone = st.clone();
            st.shutdown().await.expect("primary shutdown");
            assert!(
                !sidecar_path(&db_path, "-wal").exists()
                    && !sidecar_path(&db_path, "-shm").exists(),
                "closing readers before writer must let SQLite unlink -wal/-shm before reopen"
            );
            extra_clone
                .shutdown()
                .await
                .expect("idempotent clone shutdown");
        }
    }

    #[tokio::test]
    async fn concurrent_clone_shutdown_serializes_and_unlinks_wal_sidecars() {
        use std::time::Duration;

        use crate::fs_sec::sidecar_path;
        use crate::handle::StorageHandle;
        use crate::models::{NamespaceRecord, StorageOptions};
        use tdl_core::Namespace;

        let tmp = tempfile::tempdir().expect("tempdir");
        for round in 0..10i64 {
            let st = StorageHandle::open(StorageOptions::in_data_dir(tmp.path()))
                .await
                .expect("open storage");
            let db_path = st.db_path().to_path_buf();
            let ns = Namespace::new(format!("cns_{round}")).expect("ns");
            st.upsert_namespace_profile(NamespaceRecord::new(ns, "builtin", None, 2, 2000 + round))
                .await
                .expect("write");

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
            let st_reader = st.clone();
            let reader_task = tokio::spawn(async move {
                st_reader
                    .inner
                    .read_pool
                    .query(move |conn| {
                        let count: i64 = conn
                            .query_row("SELECT COUNT(*) FROM namespaces;", [], |r| r.get(0))
                            .expect("reader query");
                        assert!(count >= 1);
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv();
                        Ok(())
                    })
                    .await
            });

            entered_rx.await.expect("reader entered");

            let s1 = st.clone();
            let s2 = st;
            let mut sd1 = tokio::spawn(async move { s1.shutdown().await });
            let mut sd2 = tokio::spawn(async move { s2.shutdown().await });

            tokio::time::sleep(Duration::from_millis(15)).await;
            assert!(
                !sd1.is_finished() && !sd2.is_finished(),
                "neither clone may complete shutdown while a reader query is in flight"
            );

            release_tx.send(()).expect("release reader");
            reader_task.await.expect("reader join").expect("reader ok");

            tokio::select! {
                r1 = &mut sd1 => {
                    r1.expect("sd1 join").expect("sd1 ok");
                    assert!(
                        !sidecar_path(&db_path, "-wal").exists()
                            && !sidecar_path(&db_path, "-shm").exists(),
                        "first shutdown clone must finish only after WAL sidecars are unlinked"
                    );
                    sd2.await.expect("sd2 join").expect("sd2 ok");
                }
                r2 = &mut sd2 => {
                    r2.expect("sd2 join").expect("sd2 ok");
                    assert!(
                        !sidecar_path(&db_path, "-wal").exists()
                            && !sidecar_path(&db_path, "-shm").exists(),
                        "first shutdown clone must finish only after WAL sidecars are unlinked"
                    );
                    sd1.await.expect("sd1 join").expect("sd1 ok");
                }
            }
        }
    }

    #[tokio::test]
    async fn abandoning_shutdown_does_not_leave_the_writer_open() {
        use std::time::Duration;

        use crate::fs_sec::sidecar_path;
        use crate::handle::StorageHandle;
        use crate::models::{NamespaceRecord, StorageOptions};
        use tdl_core::Namespace;

        let tmp = tempfile::tempdir().expect("tempdir");
        let st = StorageHandle::open(StorageOptions::in_data_dir(tmp.path()))
            .await
            .expect("open storage");
        st.upsert_namespace_profile(NamespaceRecord::new(
            Namespace::default(),
            "builtin",
            None,
            2,
            1000,
        ))
        .await
        .expect("write before shutdown");
        let db_path = st.db_path().to_path_buf();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let reader = st.clone();
        let query = tokio::spawn(async move {
            reader
                .inner
                .read_pool
                .query(move |_| {
                    entered_tx.send(()).expect("reader entered");
                    let _ = release_rx.recv();
                    Ok(())
                })
                .await
        });
        let deadline = Duration::from_secs(10);
        tokio::time::timeout(deadline, entered_rx)
            .await
            .expect("reader started")
            .expect("reader entered");

        let caller = tokio::spawn(st.clone().shutdown());
        tokio::time::timeout(deadline, async {
            while st.inner.writer_join.try_lock().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown started draining readers");
        caller.abort();
        assert!(caller.await.is_err_and(|e| e.is_cancelled()));

        let retry = st.clone().shutdown();
        tokio::pin!(retry);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut retry)
                .await
                .is_err(),
            "shutdown must still be waiting for the reader"
        );
        release_tx.send(()).expect("release reader");
        query.await.expect("reader join").expect("query ok");
        tokio::time::timeout(deadline, &mut retry)
            .await
            .expect("shutdown completed")
            .expect("shutdown ok");
        assert!(!sidecar_path(&db_path, "-wal").exists());
        assert!(!sidecar_path(&db_path, "-shm").exists());
        assert!(matches!(
            st.list_namespaces().await,
            Err(StorageError::ActorClosed)
        ));
    }
}
