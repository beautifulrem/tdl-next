mod transfers;

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use tdl_core::{Namespace, TransferId};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::error::StorageError;
use crate::migrations::{open_writer_connection, verify_integrity};
use crate::models::{
    CachedPeerRecord, DcEndpointRecord, NamespaceRecord, ReconcileReport, StorageMetrics,
    StorageOptions,
};
use crate::pool::WalReadPool;
use crate::queries::{
    query_all_namespaces, query_app_metadata, query_app_metadata_prefix, query_journal_mode,
    query_namespace, query_schema_version,
};
use crate::reconcile::reconcile_storage;
use crate::writer::{
    AtomicMetrics, OverlayEntry, OverlayMap, PreparedSession, WriteCommand, WriterConfig,
    delete_app_metadata_tx, delete_namespace_tx, enforce_sidecar_permissions_or_warn,
    import_prepared_tx, run_writer_actor, save_app_metadata_tx, save_dc_endpoints_tx,
    save_session_split_tx, upsert_namespace_profile_tx, upsert_peers_tx,
};

const TASK_LOCK_SHARDS: usize = 64;

pub(super) struct StorageInner {
    pub(super) db_path: PathBuf,
    pub(super) writer_tx: mpsc::Sender<WriteCommand>,
    pub(super) writer_join: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    pub(super) read_pool: WalReadPool,
    pub(super) overlay: OverlayMap,
    pub(super) flush_seq: Arc<AtomicU64>,
    pub(super) ns_sync: tokio::sync::RwLock<()>,
    pub(super) task_locks: Vec<tokio::sync::Mutex<()>>,
    pub(super) metrics: Arc<AtomicMetrics>,
}

impl StorageInner {
    pub(super) async fn lock_task(
        &self,
        id: TransferId,
    ) -> (
        tokio::sync::MutexGuard<'_, ()>,
        tokio::sync::RwLockReadGuard<'_, ()>,
    ) {
        // Namespace exclusion always precedes the per-task shard lock.
        let namespace = self.ns_sync.read().await;
        let mut hasher = DefaultHasher::new();
        id.hash(&mut hasher);
        let idx = (hasher.finish() as usize) % self.task_locks.len();
        (self.task_locks[idx].lock().await, namespace)
    }
}

/// Async handle to the single-writer SQLite WAL actor and concurrent WAL read pool.
#[derive(Clone)]
pub struct StorageHandle {
    pub(super) inner: Arc<StorageInner>,
}

impl fmt::Debug for StorageHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageHandle")
            .field("db_path", &self.inner.db_path)
            .field("metrics", &self.metrics())
            .finish()
    }
}

impl StorageHandle {
    /// Opens (or creates) the SQLite WAL database using `options`, runs quick integrity check and
    /// schema migrations, enforces `0o700`/`0o600` permissions, and starts the single-writer actor.
    pub async fn open(options: StorageOptions) -> Result<Self, StorageError> {
        Self::open_inner(options, None).await
    }

    /// Open storage with interruptible SQLite lock waits for the lifetime of
    /// this handle and its clones. Cancellation only stops retries on contention.
    pub async fn open_with_lock_cancellation(
        options: StorageOptions,
        cancel: CancellationToken,
    ) -> Result<Self, StorageError> {
        Self::open_inner(options, Some(cancel)).await
    }

    async fn open_inner(
        options: StorageOptions,
        cancel: Option<CancellationToken>,
    ) -> Result<Self, StorageError> {
        let writer_queue_capacity = options.writer_queue_capacity.max(16);
        if writer_queue_capacity > Semaphore::MAX_PERMITS {
            return Err(tdl_core::CoreError::InvalidConfig(format!(
                "writer_queue_capacity must be <= {}, got {writer_queue_capacity}",
                Semaphore::MAX_PERMITS
            ))
            .into());
        }
        let now_ms = tdl_core::now_unix_ms();
        let db_path = options.db_path.clone();
        let db_path_open = db_path.clone();
        let read_pool_size = options.read_pool_size;

        let (writer_conn, read_pool) = tokio::task::spawn_blocking(move || {
            let writer = open_writer_connection(&db_path_open, now_ms, cancel.as_ref())?;
            let pool = WalReadPool::new(db_path_open, read_pool_size, cancel)?;
            Ok::<_, StorageError>((writer, pool))
        })
        .await
        .map_err(|e| StorageError::Sqlite(format!("open storage task panicked: {e}")))??;
        let overlay: OverlayMap = Arc::new(RwLock::new(HashMap::new()));
        let flush_seq = Arc::new(AtomicU64::new(0));
        let metrics = Arc::new(AtomicMetrics::default());

        let (writer_tx, writer_rx) = mpsc::channel(writer_queue_capacity);
        let rt = tokio::runtime::Handle::current();
        let cfg = WriterConfig {
            db_path: db_path.clone(),
            flush_interval: options.bitmap_flush_interval,
            flush_batch_size: options.bitmap_flush_batch_size.max(1),
            overlay: Arc::clone(&overlay),
            flush_seq: Arc::clone(&flush_seq),
            metrics: Arc::clone(&metrics),
        };

        let writer_join = tokio::task::spawn_blocking(move || {
            run_writer_actor(rt, writer_conn, writer_rx, cfg);
        });

        let task_locks = (0..TASK_LOCK_SHARDS)
            .map(|_| tokio::sync::Mutex::new(()))
            .collect();

        Ok(Self {
            inner: Arc::new(StorageInner {
                db_path,
                writer_tx,
                writer_join: tokio::sync::Mutex::new(Some(writer_join)),
                read_pool,
                overlay,
                flush_seq,
                ns_sync: tokio::sync::RwLock::new(()),
                task_locks,
                metrics,
            }),
        })
    }

    /// Opens SQLite storage at `<data_dir>/tdln.sqlite` with default options.
    pub async fn open_in_dir(data_dir: &Path) -> Result<Self, StorageError> {
        Self::open(StorageOptions::in_data_dir(data_dir)).await
    }

    /// Returns the database path.
    pub fn db_path(&self) -> &Path {
        &self.inner.db_path
    }

    /// Returns a point-in-time snapshot of storage actor metrics.
    pub fn metrics(&self) -> StorageMetrics {
        let pending_overlay_bitmaps = self
            .inner
            .overlay
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .len();
        StorageMetrics {
            pending_overlay_bitmaps,
            total_writes: self.inner.metrics.total_writes.load(Ordering::Relaxed),
            total_bitmap_flushes: self
                .inner
                .metrics
                .total_bitmap_flushes
                .load(Ordering::Relaxed),
            wal_checkpoint_count: self
                .inner
                .metrics
                .wal_checkpoint_count
                .load(Ordering::Relaxed),
        }
    }

    async fn send_control(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<(), StorageError>>) -> WriteCommand,
    ) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(build(reply))
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    pub(super) async fn run_write<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut rusqlite::Connection, &WriterConfig) -> Result<T, StorageError>
        + Send
        + 'static,
    ) -> Result<T, StorageError> {
        let (reply, rx) = oneshot::channel();
        let job = Box::new(
            move |ctx: Result<
                (&mut rusqlite::Connection, &WriterConfig, &mut bool),
                StorageError,
            >| {
                let res = ctx.and_then(|(conn, cfg, sidecar_ready)| {
                    let out = f(conn, cfg)?;
                    cfg.metrics.total_writes.fetch_add(1, Ordering::Relaxed);
                    enforce_sidecar_permissions_or_warn(&cfg.db_path, sidecar_ready);
                    Ok(out)
                });
                let _ = reply.send(res);
            },
        );
        self.inner
            .writer_tx
            .send(WriteCommand::Immediate(job))
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    pub(super) async fn read_consistent<Q, F, D, R, M>(
        &self,
        make_query: Q,
        merge: M,
    ) -> Result<R, StorageError>
    where
        Q: Fn() -> F,
        F: FnOnce(&rusqlite::Connection) -> Result<D, StorageError> + Send + 'static,
        D: Send + 'static,
        M: Fn(D, &HashMap<TransferId, OverlayEntry>) -> R,
    {
        loop {
            let seq_before = self.inner.flush_seq.load(Ordering::Acquire);
            if seq_before & 1 != 0 {
                tokio::task::yield_now().await;
                continue;
            }
            let db_val = self.inner.read_pool.query(make_query()).await?;
            let merged = {
                let overlay = self.inner.overlay.read().unwrap_or_else(|p| p.into_inner());
                let seq_after = self.inner.flush_seq.load(Ordering::Acquire);
                if seq_before != seq_after {
                    continue;
                }
                merge(db_val, &overlay)
            };
            return Ok(merged);
        }
    }

    /// Runs `f` on a pooled reader inside one read transaction directly on the caller's blocking
    /// thread so callers holding `SecretStore` locks avoid blocking-pool deadlocks.
    pub(crate) fn read_snapshot_blocking<F, T>(&self, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(&rusqlite::Connection) -> Result<T, StorageError>,
    {
        self.inner.read_pool.query_blocking(|conn| {
            let tx = conn.unchecked_transaction()?;
            f(&tx)
        })
    }

    /// Inserts or updates non-secret account profile metadata for a namespace.
    pub async fn upsert_namespace_profile(
        &self,
        record: NamespaceRecord,
    ) -> Result<(), StorageError> {
        if record.home_dc <= 0 {
            return Err(StorageError::Domain(tdl_core::CoreError::InvalidConfig(
                format!(
                    "invalid non-positive home_dc {} for namespace '{}'",
                    record.home_dc, record.namespace
                ),
            )));
        }
        self.run_write(move |conn, _| upsert_namespace_profile_tx(conn, &record))
            .await
    }

    /// Queries a single namespace record.
    pub async fn get_namespace(
        &self,
        namespace: &Namespace,
    ) -> Result<Option<NamespaceRecord>, StorageError> {
        let ns_str = namespace.to_string();
        self.inner
            .read_pool
            .query(move |conn| query_namespace(conn, &ns_str))
            .await
    }

    /// Fills missing names only for the current owner, without recreating a deleted namespace.
    pub async fn backfill_profile(
        &self,
        namespace: &Namespace,
        user: tdl_protocol::UserSummary,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let namespace = namespace.clone();
        self.run_write(move |conn, _| {
            crate::writer::backfill_profile_tx(conn, &namespace, &user, now_ms)
        })
        .await
    }

    /// Lists all persisted namespaces sorted lexicographically.
    pub async fn list_namespaces(&self) -> Result<Vec<NamespaceRecord>, StorageError> {
        self.inner.read_pool.query(query_all_namespaces).await
    }

    /// Acquires exclusive namespace synchronization prior to entering a blocking purge task.
    pub(crate) async fn write_ns_sync(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.inner.ns_sync.write().await
    }

    /// Deletes a namespace and cascades all SQLite rows associated with it.
    /// Caller must hold [`Self::write_ns_sync`].
    pub(crate) async fn delete_namespace_unlocked(
        &self,
        namespace: &Namespace,
    ) -> Result<(), StorageError> {
        let namespace = namespace.clone();
        self.run_write(move |conn, cfg| {
            delete_namespace_tx(conn, &namespace, &cfg.overlay, &cfg.flush_seq)
        })
        .await
    }

    /// Upserts cached peer metadata for a namespace.
    pub async fn upsert_peers(
        &self,
        namespace: &Namespace,
        peers: Vec<CachedPeerRecord>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let namespace = namespace.clone();
        self.run_write(move |conn, _| upsert_peers_tx(conn, &namespace, None, &peers, now_ms))
            .await
    }

    /// Writes a backend's peer cache only if the namespace still belongs to that account.
    pub async fn upsert_peers_for_account(
        &self,
        namespace: &Namespace,
        owner: i64,
        peers: Vec<CachedPeerRecord>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let namespace = namespace.clone();
        self.run_write(move |conn, _| {
            upsert_peers_tx(conn, &namespace, Some(owner), &peers, now_ms)
        })
        .await
    }

    /// Saves non-secret DC endpoint mappings for a namespace (ZERO `auth_key` columns).
    pub async fn save_dc_endpoints(
        &self,
        namespace: &Namespace,
        endpoints: &[DcEndpointRecord],
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let namespace = namespace.clone();
        let endpoints = endpoints.to_vec();
        self.run_write(move |conn, _| save_dc_endpoints_tx(conn, &namespace, &endpoints, now_ms))
            .await
    }

    /// Stores an arbitrary non-secret JSON metadata blob under `key`.
    pub async fn save_app_metadata(
        &self,
        key: &str,
        value_json: &str,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let key = key.to_string();
        let value_json = value_json.to_string();
        self.run_write(move |conn, _| save_app_metadata_tx(conn, &[(key, value_json)], now_ms))
            .await
    }

    /// Stores a batch of metadata entries atomically, including all or none on failure.
    pub async fn save_app_metadata_batch(
        &self,
        entries: Vec<(String, String)>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.run_write(move |conn, _| save_app_metadata_tx(conn, &entries, now_ms))
            .await
    }

    /// Removes the `app_metadata` entry under `key`, if there is one.
    pub async fn delete_app_metadata(&self, key: &str) -> Result<(), StorageError> {
        let key = key.to_string();
        self.run_write(move |conn, _| delete_app_metadata_tx(conn, &key))
            .await
    }

    /// Replaces a pending value only if this operation still owns it.
    pub async fn replace_app_metadata_if(
        &self,
        key: &str,
        expected: &str,
        value_json: &str,
        now_ms: i64,
    ) -> Result<bool, StorageError> {
        let args = (
            key.to_owned(),
            expected.to_owned(),
            value_json.to_owned(),
            now_ms,
        );
        self.run_write(move |conn, _| {
            let changed = conn
                .prepare_cached(
                    "UPDATE app_metadata SET value_json = ?3, updated_at_ms = ?4
                     WHERE key = ?1 AND value_json = ?2",
                )?
                .execute(args)?;
            Ok(changed == 1)
        })
        .await
    }

    /// Removes a mapping only if it still belongs to the expected operation.
    pub async fn delete_app_metadata_if(
        &self,
        key: &str,
        expected: &str,
    ) -> Result<bool, StorageError> {
        let args = [key.to_owned(), expected.to_owned()];
        self.run_write(move |conn, _| {
            let removed = conn
                .prepare_cached("DELETE FROM app_metadata WHERE key = ?1 AND value_json = ?2")?
                .execute(args)?;
            Ok(removed != 0)
        })
        .await
    }

    /// Loads an `app_metadata` entry by key.
    pub async fn get_app_metadata(&self, key: &str) -> Result<Option<String>, StorageError> {
        let key_str = key.to_string();
        self.inner
            .read_pool
            .query(move |conn| query_app_metadata(conn, &key_str))
            .await
    }

    /// Read a key and its optional alias from the same snapshot, with their update times.
    pub async fn get_app_metadata_pair(
        &self,
        key: &str,
        alias: Option<&str>,
    ) -> Result<[Option<(String, i64)>; 2], StorageError> {
        let keys = (key.to_owned(), alias.map(str::to_owned));
        self.inner.read_pool.query(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT key != ?1, value_json, updated_at_ms FROM app_metadata WHERE key IN (?1, ?2)"
            )?;
            let mut rows = stmt.query(keys)?;
            let mut values = [None, None];
            while let Some(row) = rows.next()? {
                let alias: bool = row.get(0)?;
                values[usize::from(alias)] = Some((row.get(1)?, row.get(2)?));
            }
            Ok(values)
        }).await
    }

    /// Loads all metadata entries whose keys start with `prefix`.
    pub async fn list_app_metadata_prefix(
        &self,
        prefix: &str,
    ) -> Result<Vec<(String, String)>, StorageError> {
        self.filter_app_metadata_prefix(prefix, |key, raw| Some((key, raw)))
            .await
    }

    /// Select metadata in key order without buffering unrelated values in memory.
    pub async fn filter_app_metadata_prefix<T: Send + 'static>(
        &self,
        prefix: &str,
        select: impl FnMut(String, String) -> Option<T> + Send + 'static,
    ) -> Result<Vec<T>, StorageError> {
        let prefix = prefix.to_string();
        self.inner
            .read_pool
            .query(move |conn| query_app_metadata_prefix(conn, &prefix, select))
            .await
    }

    pub(crate) async fn save_session_split_atomic(
        &self,
        session: PreparedSession,
    ) -> Result<crate::SessionRevision, StorageError> {
        self.run_write(move |conn, _| save_session_split_tx(conn, session))
            .await
    }

    pub(crate) async fn import_prepared_atomic(
        &self,
        items: Vec<PreparedSession>,
    ) -> Result<(), StorageError> {
        self.run_write(move |conn, _| import_prepared_tx(conn, items))
            .await
    }

    /// Runs `PRAGMA integrity_check` on the database.
    pub async fn integrity_check(&self) -> Result<String, StorageError> {
        self.inner.read_pool.query(verify_integrity).await
    }

    /// Queries the active SQLite `PRAGMA journal_mode`.
    pub async fn journal_mode(&self) -> Result<String, StorageError> {
        self.inner.read_pool.query(query_journal_mode).await
    }

    /// Queries the SQLite `PRAGMA user_version`.
    pub async fn schema_version(&self) -> Result<u32, StorageError> {
        self.inner.read_pool.query(query_schema_version).await
    }

    /// Drains the chunk bitmaps batched by [`Self::mark_chunk_done`] into SQLite.
    ///
    /// Only `mark_chunk_done` is batched: every other write has already committed by the time
    /// its future resolves, so this is not needed as a barrier after them.
    ///
    /// A batched update SQLite can never store (a constraint violation or an out-of-range size)
    /// is discarded and logged rather than returned, so it cannot hold up later writes; any other
    /// failure is returned and the updates stay batched for a retry.
    pub async fn flush(&self) -> Result<(), StorageError> {
        self.send_control(|reply| WriteCommand::Flush { reply })
            .await
    }

    /// Reconciles active/interrupted tasks and `.part` staging files against SQLite bitmaps on startup.
    pub async fn reconcile_on_startup(&self, now_ms: i64) -> Result<ReconcileReport, StorageError> {
        self.reconcile_with_reservations(now_ms, &HashSet::new())
            .await
    }

    /// Leave publication checks for the reserved downloads to their plan's workers.
    pub async fn reconcile_with_reservations(
        &self,
        now_ms: i64,
        reserved: &HashSet<TransferId>,
    ) -> Result<ReconcileReport, StorageError> {
        reconcile_storage(self, now_ms, reserved).await
    }

    /// Release one owner's handle and drain storage only if no other owner
    /// remains. Concurrent owners cannot both win the final shutdown.
    pub async fn shutdown_if_last(self) -> Result<(), StorageError> {
        let Some(inner) = Arc::into_inner(self.inner) else {
            return Ok(());
        };
        Self {
            inner: Arc::new(inner),
        }
        .shutdown()
        .await
    }

    /// Gracefully drains pooled WAL readers, flushes pending writes, checkpoints WAL (`TRUNCATE`),
    /// closes the writer SQLite handle, and awaits writer thread termination.
    /// Once started, shutdown continues even if its caller stops waiting.
    pub async fn shutdown(self) -> Result<(), StorageError> {
        // The reader drain and writer join must outlive a canceled caller.
        tokio::spawn(self.shutdown_inner())
            .await
            .map_err(|e| StorageError::Io(format!("storage shutdown task failed: {e}")))?
    }

    async fn shutdown_inner(self) -> Result<(), StorageError> {
        let mut writer_guard = self.inner.writer_join.lock().await;
        let Some(join) = writer_guard.take() else {
            return Ok(());
        };
        self.inner.read_pool.shutdown().await;
        let res = match self
            .send_control(|reply| WriteCommand::Shutdown { reply })
            .await
        {
            Ok(()) | Err(StorageError::ActorClosed) => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(err) = join.await {
            return Err(StorageError::Io(match res {
                Ok(()) => format!("storage writer failed during shutdown: {err}"),
                Err(cause) => format!("{cause}; storage writer failed during shutdown: {err}"),
            }));
        }
        res
    }
}

#[cfg(test)]
#[tokio::test]
async fn shutdown_reports_a_writer_failure_after_the_last_reply() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let store = StorageHandle::open(StorageOptions::in_data_dir(tmp.path()))
        .await
        .expect("storage");
    {
        let mut writer = store.inner.writer_join.lock().await;
        let task = writer.take().expect("writer");
        *writer = Some(tokio::spawn(async move {
            task.await.expect("writer exit");
            panic!("simulated writer failure");
        }));
    }
    let err = store.shutdown().await.expect_err("failed writer");
    assert!(err.to_string().contains("writer"));
}
