use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::StorageError;
use crate::migrations::open_reader_connection;

/// Concurrent read-only WAL connection pool (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`).
#[derive(Debug)]
pub(crate) struct WalReadPool {
    db_path: PathBuf,
    max_conns: usize,
    semaphore: Arc<Semaphore>,
    idle: Arc<Mutex<Vec<Connection>>>,
}

impl WalReadPool {
    pub(crate) fn new(db_path: PathBuf, size: usize) -> Result<Self, StorageError> {
        let max_conns = size.clamp(1, 16);
        let mut conns = Vec::with_capacity(max_conns);
        // Eagerly open one reader connection to validate WAL reader PRAGMAs upfront.
        conns.push(open_reader_connection(&db_path)?);
        Ok(Self {
            db_path,
            max_conns,
            semaphore: Arc::new(Semaphore::new(max_conns)),
            idle: Arc::new(Mutex::new(conns)),
        })
    }

    fn run_with_permit<F, T>(
        db_path: &Path,
        idle: &Mutex<Vec<Connection>>,
        sem: &Semaphore,
        max_conns: usize,
        _permit: OwnedSemaphorePermit,
        f: F,
    ) -> Result<T, StorageError>
    where
        F: FnOnce(&Connection) -> Result<T, StorageError>,
    {
        let conn = {
            let mut guard = idle.lock().unwrap_or_else(|p| p.into_inner());
            guard.pop()
        };
        let conn = match conn {
            Some(c) => c,
            None => open_reader_connection(db_path)?,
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

        if healthy && !sem.is_closed() && !matches!(res, Err(StorageError::DatabaseCorrupted(_))) {
            let mut guard = idle.lock().unwrap_or_else(|p| p.into_inner());
            if guard.len() < max_conns {
                guard.push(conn);
            }
        }
        res
    }

    pub(crate) async fn query<F, T>(&self, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(&Connection) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        let db_path = self.db_path.clone();
        let idle = Arc::clone(&self.idle);
        let sem = Arc::clone(&self.semaphore);
        let max_conns = self.max_conns;

        tokio::task::spawn_blocking(move || {
            Self::run_with_permit(&db_path, &idle, &sem, max_conns, permit, f)
        })
        .await
        .map_err(|e| StorageError::Sqlite(format!("read task panicked: {e}")))?
    }

    /// Runs `f` directly on the caller's existing blocking thread so callers already inside
    /// `spawn_blocking` (e.g. holding `SecretStore` guards) never deadlock on nested blocking work.
    pub(crate) fn query_blocking<F, T>(
        &self,
        rt: &tokio::runtime::Handle,
        f: F,
    ) -> Result<T, StorageError>
    where
        F: FnOnce(&Connection) -> Result<T, StorageError>,
    {
        let permit = rt
            .block_on(self.semaphore.clone().acquire_owned())
            .map_err(|_| StorageError::ActorClosed)?;
        Self::run_with_permit(
            &self.db_path,
            &self.idle,
            &self.semaphore,
            self.max_conns,
            permit,
            f,
        )
    }

    /// Drains all in-flight queries and synchronously closes every pooled reader connection so no
    /// `-wal` / `-shm` file handles outlive the writer connection on Windows.
    pub(crate) async fn shutdown(&self) {
        let permits = u32::try_from(self.max_conns).unwrap_or(16);
        let acquired = if !self.semaphore.is_closed() {
            self.semaphore
                .clone()
                .acquire_many_owned(permits)
                .await
                .ok()
        } else {
            None
        };
        self.semaphore.close();
        let idle = Arc::clone(&self.idle);
        let _ = tokio::task::spawn_blocking(move || {
            let conns: Vec<Connection> = {
                let mut guard = idle.lock().unwrap_or_else(|p| p.into_inner());
                std::mem::take(&mut *guard)
            };
            drop(conns);
            drop(acquired);
        })
        .await;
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
        let writer = open_writer_connection(&db_path, 100).expect("open writer");
        let pool = WalReadPool::new(db_path, 1).expect("open pool");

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
