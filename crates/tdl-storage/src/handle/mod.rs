mod transfers;

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use tdl_core::{AppConfig, AppProfile, ChunkBitmap, Namespace, TransferId};
use tdl_protocol::SnapshotUpdatesState;
use tokio::sync::{mpsc, oneshot};

use crate::error::StorageError;
use crate::migrations::{open_writer_connection, verify_integrity};
use crate::models::{
    CachedPeerRecord, ConfigAuditEntry, DcEndpointRecord, NamespaceRecord, ReconcileReport,
    RedactedConfigSummary, StorageMetrics, StorageOptions,
};
use crate::pool::WalReadPool;
use crate::queries::{
    query_all_namespaces, query_app_metadata, query_config_audits, query_dc_endpoints,
    query_journal_mode, query_namespace, query_peers, query_schema_version, query_updates_state,
};
use crate::reconcile::reconcile_storage;
use crate::writer::{
    AtomicMetrics, OverlayMap, PreparedNamespaceImport, PreparedSessionMeta, WriteCommand,
    WriterConfig, run_writer_actor,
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
    pub(super) fn task_shard_lock(&self, id: TransferId) -> &tokio::sync::Mutex<()> {
        let mut hasher = DefaultHasher::new();
        id.hash(&mut hasher);
        let idx = (hasher.finish() as usize) % self.task_locks.len();
        &self.task_locks[idx]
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
        let now_ms = current_unix_ms();
        let db_path = options.db_path.clone();
        let db_path_open = db_path.clone();
        let read_pool_size = options.read_pool_size;

        let (writer_conn, read_pool) = tokio::task::spawn_blocking(move || {
            let writer = open_writer_connection(&db_path_open, now_ms)?;
            let pool = WalReadPool::new(db_path_open, read_pool_size)?;
            Ok::<_, StorageError>((writer, pool))
        })
        .await
        .map_err(|e| StorageError::Sqlite(format!("open storage task panicked: {e}")))??;
        let overlay: OverlayMap = Arc::new(RwLock::new(HashMap::new()));
        let flush_seq = Arc::new(AtomicU64::new(0));
        let metrics = Arc::new(AtomicMetrics::default());

        let (writer_tx, writer_rx) = mpsc::channel(options.writer_queue_capacity.max(16));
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
            total_bitmap_batches: self
                .inner
                .metrics
                .total_bitmap_batches
                .load(Ordering::Relaxed),
            wal_checkpoint_count: self
                .inner
                .metrics
                .wal_checkpoint_count
                .load(Ordering::Relaxed),
        }
    }

    pub(super) async fn send_write<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, StorageError>>) -> WriteCommand,
    ) -> Result<T, StorageError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(build(reply))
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
        M: Fn(D, &HashMap<TransferId, (usize, ChunkBitmap)>) -> R,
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

    /// Ensures `namespace` exists in the `namespaces` table without overwriting existing fields.
    pub async fn ensure_namespace(
        &self,
        namespace: &Namespace,
        app_kind: &str,
        api_id: Option<i32>,
        home_dc: i32,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.send_write(|reply| WriteCommand::EnsureNamespace {
            namespace: namespace.clone(),
            app_kind: app_kind.to_string(),
            api_id,
            home_dc,
            now_ms,
            reply,
        })
        .await
    }

    /// Inserts or updates non-secret account profile metadata for a namespace.
    pub async fn upsert_namespace_profile(
        &self,
        record: NamespaceRecord,
    ) -> Result<(), StorageError> {
        self.send_write(|reply| WriteCommand::UpsertNamespaceProfile { record, reply })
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

    /// Lists all persisted namespaces sorted lexicographically.
    pub async fn list_namespaces(&self) -> Result<Vec<NamespaceRecord>, StorageError> {
        self.inner.read_pool.query(query_all_namespaces).await
    }

    /// Deletes a namespace and cascades all SQLite rows associated with it.
    pub async fn delete_namespace(&self, namespace: &Namespace) -> Result<(), StorageError> {
        let _ns_guard = self.inner.ns_sync.write().await;
        self.send_write(|reply| WriteCommand::DeleteNamespace {
            namespace: namespace.clone(),
            reply,
        })
        .await
    }

    /// Upserts cached peer metadata for a namespace.
    pub async fn upsert_peers(
        &self,
        namespace: &Namespace,
        peers: &[CachedPeerRecord],
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.send_write(|reply| WriteCommand::UpsertPeers {
            namespace: namespace.clone(),
            peers: peers.to_vec(),
            now_ms,
            reply,
        })
        .await
    }

    /// Lists cached peers for a namespace.
    pub async fn list_peers(
        &self,
        namespace: &Namespace,
    ) -> Result<Vec<CachedPeerRecord>, StorageError> {
        let ns_str = namespace.to_string();
        self.inner
            .read_pool
            .query(move |conn| query_peers(conn, &ns_str))
            .await
    }

    /// Saves non-secret DC endpoint mappings for a namespace (ZERO `auth_key` columns).
    pub async fn save_dc_endpoints(
        &self,
        namespace: &Namespace,
        endpoints: &[DcEndpointRecord],
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.send_write(|reply| WriteCommand::SaveDcEndpoints {
            namespace: namespace.clone(),
            endpoints: endpoints.to_vec(),
            now_ms,
            reply,
        })
        .await
    }

    /// Lists non-secret DC endpoint mappings for a namespace.
    pub async fn list_dc_endpoints(
        &self,
        namespace: &Namespace,
    ) -> Result<Vec<DcEndpointRecord>, StorageError> {
        let ns_str = namespace.to_string();
        self.inner
            .read_pool
            .query(move |conn| query_dc_endpoints(conn, &ns_str))
            .await
    }

    /// Saves MTProto updates state and per-channel `pts` state for a namespace.
    pub async fn save_updates_state(
        &self,
        namespace: &Namespace,
        state: &SnapshotUpdatesState,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.send_write(|reply| WriteCommand::SaveUpdatesState {
            namespace: namespace.clone(),
            state: state.clone(),
            now_ms,
            reply,
        })
        .await
    }

    /// Loads MTProto updates state and channel `pts` for a namespace.
    pub async fn load_updates_state(
        &self,
        namespace: &Namespace,
    ) -> Result<Option<SnapshotUpdatesState>, StorageError> {
        let ns_str = namespace.to_string();
        self.inner
            .read_pool
            .query(move |conn| query_updates_state(conn, &ns_str))
            .await
    }

    /// Records a strictly redacted configuration audit event (`api_hash` and proxy passwords stripped).
    pub async fn save_config_audit(
        &self,
        namespace: &Namespace,
        cfg: &AppConfig,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let summary = RedactedConfigSummary::from_app_config(cfg);
        self.send_write(|reply| WriteCommand::SaveConfigAudit {
            namespace: namespace.clone(),
            summary,
            now_ms,
            reply,
        })
        .await
    }

    /// Queries redacted configuration audit rows for a namespace.
    pub async fn list_config_audits(
        &self,
        namespace: &Namespace,
        limit: usize,
    ) -> Result<Vec<ConfigAuditEntry>, StorageError> {
        let ns_str = namespace.to_string();
        let limit_i64 = i64::try_from(limit.min(1000)).unwrap_or(1000);
        self.inner
            .read_pool
            .query(move |conn| query_config_audits(conn, &ns_str, limit_i64))
            .await
    }

    /// Stores an arbitrary non-secret JSON metadata blob under `key`.
    pub async fn save_app_metadata(
        &self,
        key: &str,
        value_json: &str,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.send_write(|reply| WriteCommand::SaveAppMetadata {
            key: key.to_string(),
            value_json: value_json.to_string(),
            now_ms,
            reply,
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

    pub(crate) async fn save_session_split_atomic(
        &self,
        namespace: &Namespace,
        session: PreparedSessionMeta,
        peers: Vec<CachedPeerRecord>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.send_write(|reply| WriteCommand::SaveSessionSplit {
            namespace: namespace.clone(),
            session,
            peers,
            now_ms,
            reply,
        })
        .await
    }

    pub(crate) async fn import_prepared_atomic(
        &self,
        items: Vec<PreparedNamespaceImport>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.send_write(|reply| WriteCommand::ImportPrepared {
            items,
            now_ms,
            reply,
        })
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

    /// Flushes all pending batched chunk bitmap writes to SQLite immediately.
    pub async fn flush(&self) -> Result<(), StorageError> {
        self.send_write(|reply| WriteCommand::Flush { reply }).await
    }

    /// Flushes pending writes and executes `PRAGMA wal_checkpoint(TRUNCATE)`.
    pub async fn checkpoint_truncate(&self) -> Result<(), StorageError> {
        self.send_write(|reply| WriteCommand::CheckpointTruncate { reply })
            .await
    }

    /// Reconciles active/interrupted tasks and `.part` staging files against SQLite bitmaps on startup.
    pub async fn reconcile_on_startup(&self, now_ms: i64) -> Result<ReconcileReport, StorageError> {
        reconcile_storage(self, now_ms).await
    }

    /// Gracefully drains pooled WAL readers, flushes pending writes, checkpoints WAL (`TRUNCATE`),
    /// closes the writer SQLite handle, and awaits writer thread termination.
    pub async fn shutdown(self) -> Result<(), StorageError> {
        let mut writer_guard = self.inner.writer_join.lock().await;
        if writer_guard.is_none() {
            return Ok(());
        }
        self.inner.read_pool.shutdown().await;
        let Some(join) = writer_guard.take() else {
            return Ok(());
        };
        let res = match self
            .send_write(|reply| WriteCommand::Shutdown { reply })
            .await
        {
            Ok(()) => Ok(()),
            Err(StorageError::ActorClosed) => Ok(()),
            Err(e) => Err(e),
        };
        let _ = join.await;
        res
    }

    pub(crate) fn app_kind_label(profile: &AppProfile) -> &'static str {
        match profile {
            AppProfile::Builtin { .. } => "builtin",
            AppProfile::Desktop { .. } => "desktop",
            AppProfile::Custom { .. } => "custom",
        }
    }
}

pub(crate) fn current_unix_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}
