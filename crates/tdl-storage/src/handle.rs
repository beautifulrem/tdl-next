use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use rusqlite::{OptionalExtension, params};
use tdl_core::{
    AppConfig, AppProfile, ChunkBitmap, Namespace, TransferId, TransferKind, TransferState,
    TransferTask,
};
use tdl_protocol::{SnapshotChannelState, SnapshotUpdatesState};
use tokio::sync::{mpsc, oneshot};

use crate::error::StorageError;
use crate::migrations::{open_writer_connection, verify_integrity};
use crate::models::{
    CachedPeerRecord, ConfigAuditEntry, DcEndpointRecord, NamespaceRecord, ReconcileReport,
    RedactedConfigSummary, StorageMetrics, StorageOptions, TransferHistoryEntry, i64_to_u64,
    peer_kind_from_str, transfer_kind_from_str, transfer_state_from_str, transfer_state_to_str,
};
use crate::pool::WalReadPool;
use crate::reconcile::reconcile_storage;
use crate::writer::{
    AtomicMetrics, OverlayMap, PreparedNamespaceImport, PreparedSessionMeta, WriteCommand,
    WriterConfig, load_bitmap_row, load_task_row, raw_task_to_domain, row_to_raw_task,
    run_writer_actor,
};

const TASK_LOCK_SHARDS: usize = 64;

struct StorageInner {
    db_path: PathBuf,
    writer_tx: mpsc::Sender<WriteCommand>,
    read_pool: WalReadPool,
    overlay: OverlayMap,
    flush_seq: Arc<AtomicU64>,
    ns_sync: tokio::sync::RwLock<()>,
    task_locks: Vec<tokio::sync::Mutex<()>>,
    metrics: Arc<AtomicMetrics>,
}

impl StorageInner {
    fn task_shard_lock(&self, id: TransferId) -> &tokio::sync::Mutex<()> {
        let mut hasher = DefaultHasher::new();
        id.hash(&mut hasher);
        let idx = (hasher.finish() as usize) % self.task_locks.len();
        &self.task_locks[idx]
    }
}

/// Async handle to the single-writer SQLite WAL actor and concurrent WAL read pool.
#[derive(Clone)]
pub struct StorageHandle {
    inner: Arc<StorageInner>,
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
    /// Opens (or creates) the SQLite WAL database using `options`, runs integrity check and
    /// schema migrations, enforces `0o700`/`0o600` permissions, and starts the single-writer actor.
    pub async fn open(options: StorageOptions) -> Result<Self, StorageError> {
        let now_ms = current_unix_ms();
        let db_path = options.db_path.clone();
        let db_path_open = db_path.clone();

        let writer_conn =
            tokio::task::spawn_blocking(move || open_writer_connection(&db_path_open, now_ms))
                .await
                .map_err(|e| StorageError::Sqlite(format!("open writer task panicked: {e}")))??;

        let read_pool = WalReadPool::new(db_path.clone(), options.read_pool_size)?;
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

        tokio::task::spawn_blocking(move || {
            run_writer_actor(rt, writer_conn, writer_rx, cfg);
        });

        let task_locks = (0..TASK_LOCK_SHARDS)
            .map(|_| tokio::sync::Mutex::new(()))
            .collect();

        Ok(Self {
            inner: Arc::new(StorageInner {
                db_path,
                writer_tx,
                read_pool,
                overlay,
                flush_seq,
                ns_sync: tokio::sync::RwLock::new(()),
                task_locks,
                metrics,
            }),
        })
    }

    /// Opens SQLite storage at `<data_dir>/tdl.sqlite` with default options.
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

    /// Ensures `namespace` exists in the `namespaces` table without overwriting existing fields.
    pub async fn ensure_namespace(
        &self,
        namespace: &Namespace,
        app_kind: &str,
        api_id: Option<i32>,
        home_dc: i32,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::EnsureNamespace {
                namespace: namespace.clone(),
                app_kind: app_kind.to_string(),
                api_id,
                home_dc,
                now_ms,
                reply,
            })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Inserts or updates non-secret account profile metadata for a namespace.
    pub async fn upsert_namespace_profile(
        &self,
        record: NamespaceRecord,
    ) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::UpsertNamespaceProfile { record, reply })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Queries a single namespace record.
    pub async fn get_namespace(
        &self,
        namespace: &Namespace,
    ) -> Result<Option<NamespaceRecord>, StorageError> {
        let ns_str = namespace.to_string();
        self.inner
            .read_pool
            .query(move |conn| {
                let row: Option<NamespaceRawRow> = conn
                    .query_row(
                        "SELECT namespace, app_kind, api_id, home_dc, user_id, username,
                                first_name, last_name, is_bot, secret_ref, created_at_ms, updated_at_ms
                         FROM namespaces WHERE namespace = ?1;",
                        params![ns_str],
                        row_to_namespace_raw,
                    )
                    .optional()?;
                row.map(raw_to_namespace_record).transpose()
            })
            .await
    }

    /// Lists all persisted namespaces sorted lexicographically.
    pub async fn list_namespaces(&self) -> Result<Vec<NamespaceRecord>, StorageError> {
        self.inner
            .read_pool
            .query(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT namespace, app_kind, api_id, home_dc, user_id, username,
                            first_name, last_name, is_bot, secret_ref, created_at_ms, updated_at_ms
                     FROM namespaces ORDER BY namespace ASC;",
                )?;
                let rows = stmt.query_map([], row_to_namespace_raw)?;
                let mut out = Vec::new();
                for item in rows {
                    out.push(raw_to_namespace_record(item?)?);
                }
                Ok(out)
            })
            .await
    }

    /// Deletes a namespace and cascades all SQLite rows associated with it.
    pub async fn delete_namespace(&self, namespace: &Namespace) -> Result<(), StorageError> {
        let _ns_guard = self.inner.ns_sync.write().await;
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::DeleteNamespace {
                namespace: namespace.clone(),
                reply,
            })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Inserts or updates a [`TransferTask`] and its [`ChunkBitmap`].
    pub async fn upsert_task(&self, task: &TransferTask) -> Result<(), StorageError> {
        self.upsert_task_with_crc(task, None).await
    }

    /// Inserts or updates a [`TransferTask`] along with an optional `.part` header CRC-32.
    pub async fn upsert_task_with_crc(
        &self,
        task: &TransferTask,
        part_header_crc32: Option<u32>,
    ) -> Result<(), StorageError> {
        let _ns_guard = self.inner.ns_sync.read().await;
        let _task_guard = self.inner.task_shard_lock(task.id).lock().await;
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::UpsertTask {
                task: Box::new(task.clone()),
                part_header_crc32,
                reply,
            })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Loads a [`TransferTask`] by ID, merging any uncommitted dirty bitmap from the overlay.
    pub async fn get_task(&self, id: TransferId) -> Result<Option<TransferTask>, StorageError> {
        loop {
            let seq_before = self.inner.flush_seq.load(Ordering::Acquire);
            if seq_before & 1 != 0 {
                tokio::task::yield_now().await;
                continue;
            }
            let mut task = self
                .inner
                .read_pool
                .query(move |conn| load_task_row(conn, id))
                .await?;
            let overlay_bm = {
                let overlay = self.inner.overlay.read().unwrap_or_else(|p| p.into_inner());
                overlay.get(&id).map(|(_, bm)| bm.clone())
            };
            let seq_after = self.inner.flush_seq.load(Ordering::Acquire);
            if seq_before != seq_after {
                continue;
            }
            if let (Some(t), Some(bm)) = (task.as_mut(), overlay_bm)
                && bm.total_size() == t.bitmap.total_size()
            {
                t.bitmap = bm;
            }
            return Ok(task);
        }
    }

    /// Loads multiple [`TransferTask`]s by ID in batched queries, merging uncommitted overlay bitmaps.
    pub async fn get_tasks_by_ids(
        &self,
        ids: &[TransferId],
    ) -> Result<HashMap<TransferId, TransferTask>, StorageError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let unique_ids: Vec<TransferId> = {
            let mut seen = std::collections::HashSet::with_capacity(ids.len());
            ids.iter().copied().filter(|id| seen.insert(*id)).collect()
        };
        loop {
            let seq_before = self.inner.flush_seq.load(Ordering::Acquire);
            if seq_before & 1 != 0 {
                tokio::task::yield_now().await;
                continue;
            }
            let id_strings: Vec<String> = unique_ids.iter().map(ToString::to_string).collect();
            let mut tasks: HashMap<TransferId, TransferTask> = self
                .inner
                .read_pool
                .query(move |conn| {
                    let mut map = HashMap::with_capacity(id_strings.len());
                    for chunk in id_strings.chunks(500) {
                        let placeholders = std::iter::repeat_n("?", chunk.len())
                            .collect::<Vec<_>>()
                            .join(",");
                        let sql = format!(
                            "SELECT t.id, t.namespace, t.kind, t.state, t.total_size, t.media_json,
                                    t.source_link_json, t.destination, t.staging_path, t.created_at_ms,
                                    t.updated_at_ms, t.rate_limit_until_ms, t.attempt, t.last_error,
                                    b.compact_ranges
                             FROM tasks t
                             LEFT JOIN chunk_bitmaps b ON b.task_id = t.id
                             WHERE t.id IN ({placeholders});"
                        );
                        let mut stmt = conn.prepare(&sql)?;
                        let params_refs: Vec<&dyn rusqlite::ToSql> =
                            chunk.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
                        let mut rows = stmt.query(params_refs.as_slice())?;
                        while let Some(row) = rows.next()? {
                            let raw = row_to_raw_task(row)?;
                            let task = raw_task_to_domain(raw)?;
                            map.insert(task.id, task);
                        }
                    }
                    Ok(map)
                })
                .await?;
            let overlay_snapshot: Vec<(TransferId, ChunkBitmap)> = {
                let overlay = self.inner.overlay.read().unwrap_or_else(|p| p.into_inner());
                unique_ids
                    .iter()
                    .filter_map(|id| overlay.get(id).map(|(_, bm)| (*id, bm.clone())))
                    .collect()
            };
            let seq_after = self.inner.flush_seq.load(Ordering::Acquire);
            if seq_before != seq_after {
                continue;
            }
            for (id, bm) in overlay_snapshot {
                if let Some(t) = tasks.get_mut(&id)
                    && bm.total_size() == t.bitmap.total_size()
                {
                    t.bitmap = bm;
                }
            }
            return Ok(tasks);
        }
    }

    /// Lists tasks optionally filtered by namespace and/or state, reflecting overlay bitmaps.
    pub async fn list_tasks(
        &self,
        namespace: Option<&Namespace>,
        state: Option<TransferState>,
    ) -> Result<Vec<TransferTask>, StorageError> {
        let ns_filter = namespace.map(|n| n.as_str().to_string());
        let state_filter = state.map(|s| transfer_state_to_str(s).to_string());

        loop {
            let seq_before = self.inner.flush_seq.load(Ordering::Acquire);
            if seq_before & 1 != 0 {
                tokio::task::yield_now().await;
                continue;
            }
            let ns_q = ns_filter.clone();
            let st_q = state_filter.clone();
            let mut tasks = self
                .inner
                .read_pool
                .query(move |conn| {
                    let mut sql = String::from(
                        "SELECT t.id, t.namespace, t.kind, t.state, t.total_size, t.media_json,
                                t.source_link_json, t.destination, t.staging_path, t.created_at_ms,
                                t.updated_at_ms, t.rate_limit_until_ms, t.attempt, t.last_error,
                                b.compact_ranges
                         FROM tasks t
                         LEFT JOIN chunk_bitmaps b ON b.task_id = t.id",
                    );
                    let mut clauses = Vec::new();
                    let mut binds: Vec<String> = Vec::new();
                    if let Some(ns) = ns_q {
                        clauses.push("t.namespace = ?");
                        binds.push(ns);
                    }
                    if let Some(st) = st_q {
                        clauses.push("t.state = ?");
                        binds.push(st);
                    }
                    if !clauses.is_empty() {
                        sql.push_str(" WHERE ");
                        sql.push_str(&clauses.join(" AND "));
                    }
                    sql.push_str(" ORDER BY t.created_at_ms ASC, t.id ASC;");

                    let mut stmt = conn.prepare(&sql)?;
                    let mut rows = match binds.len() {
                        0 => stmt.query([])?,
                        1 => stmt.query(params![binds[0]])?,
                        _ => stmt.query(params![binds[0], binds[1]])?,
                    };
                    let mut out = Vec::new();
                    while let Some(row) = rows.next()? {
                        let raw = row_to_raw_task(row)?;
                        out.push(raw_task_to_domain(raw)?);
                    }
                    Ok(out)
                })
                .await?;

            let overlay_snapshot: HashMap<TransferId, ChunkBitmap> = {
                let overlay = self.inner.overlay.read().unwrap_or_else(|p| p.into_inner());
                tasks
                    .iter()
                    .filter_map(|t| overlay.get(&t.id).map(|(_, bm)| (t.id, bm.clone())))
                    .collect()
            };
            let seq_after = self.inner.flush_seq.load(Ordering::Acquire);
            if seq_before != seq_after {
                continue;
            }
            for t in &mut tasks {
                if let Some(bm) = overlay_snapshot.get(&t.id)
                    && bm.total_size() == t.bitmap.total_size()
                {
                    t.bitmap = bm.clone();
                }
            }
            return Ok(tasks);
        }
    }

    /// Transitions a task's state via [`TransferTask::transition_to`] inside a SQLite transaction,
    /// flushing any pending chunk bitmaps first.
    pub async fn update_task_state(
        &self,
        id: TransferId,
        next: TransferState,
        last_error: Option<String>,
        rate_limit_until_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<TransferTask, StorageError> {
        let clear_error = last_error.is_none()
            && matches!(
                next,
                TransferState::Queued | TransferState::Running | TransferState::Completed
            );
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::UpdateTaskState {
                id,
                next,
                last_error,
                clear_error,
                rate_limit_until_ms,
                now_ms,
                reply,
            })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Deletes a transfer task and its chunk bitmap.
    pub async fn delete_task(&self, id: TransferId) -> Result<(), StorageError> {
        let _ns_guard = self.inner.ns_sync.read().await;
        let _task_guard = self.inner.task_shard_lock(id).lock().await;
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::DeleteTask { id, reply })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Records a completed chunk range into the read-through overlay and queues a batched
    /// SQLite bitmap write without blocking the transfer worker on every chunk.
    pub async fn mark_chunk_done(
        &self,
        task_id: TransferId,
        total_size: u64,
        offset: u64,
        len: u64,
        part_header_crc32: Option<u32>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let _ns_guard = self.inner.ns_sync.read().await;
        let _task_guard = self.inner.task_shard_lock(task_id).lock().await;

        let permit = self
            .inner
            .writer_tx
            .reserve()
            .await
            .map_err(|_| StorageError::ActorClosed)?;

        let updated = {
            let mut guard = self
                .inner
                .overlay
                .write()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(entry) = guard.get_mut(&task_id) {
                if entry.1.total_size() != total_size {
                    entry.1 = ChunkBitmap::new(total_size);
                }
                entry.1.mark_range_done(offset, len)?;
                entry.0 += 1;
                true
            } else {
                false
            }
        };

        if !updated {
            let seeded = match self
                .inner
                .read_pool
                .query(move |conn| load_bitmap_row(conn, task_id))
                .await?
            {
                Some((bm, _)) if bm.total_size() == total_size => bm,
                _ => ChunkBitmap::new(total_size),
            };
            let mut guard = self
                .inner
                .overlay
                .write()
                .unwrap_or_else(|p| p.into_inner());
            let entry = guard.entry(task_id).or_insert_with(|| (0, seeded));
            if entry.1.total_size() != total_size {
                entry.1 = ChunkBitmap::new(total_size);
            }
            entry.1.mark_range_done(offset, len)?;
            entry.0 += 1;
        }

        permit.send(WriteCommand::MarkChunkDone {
            task_id,
            total_size,
            offset,
            len,
            part_header_crc32,
            now_ms,
        });
        Ok(())
    }

    /// Returns the latest [`ChunkBitmap`] for `task_id` (checking uncommitted overlay first).
    pub async fn get_resume_bitmap(
        &self,
        task_id: TransferId,
    ) -> Result<Option<ChunkBitmap>, StorageError> {
        {
            let guard = self.inner.overlay.read().unwrap_or_else(|p| p.into_inner());
            if let Some((_, bm)) = guard.get(&task_id) {
                return Ok(Some(bm.clone()));
            }
        }
        loop {
            let seq_before = self.inner.flush_seq.load(Ordering::Acquire);
            if seq_before & 1 != 0 {
                tokio::task::yield_now().await;
                continue;
            }
            let row = self
                .inner
                .read_pool
                .query(move |conn| load_bitmap_row(conn, task_id))
                .await?;
            let overlay_bm = {
                let guard = self.inner.overlay.read().unwrap_or_else(|p| p.into_inner());
                guard.get(&task_id).map(|(_, bm)| bm.clone())
            };
            let seq_after = self.inner.flush_seq.load(Ordering::Acquire);
            if seq_before != seq_after {
                continue;
            }
            if let Some(bm) = overlay_bm {
                return Ok(Some(bm));
            }
            return Ok(row.map(|(bm, _)| bm));
        }
    }

    /// Returns the persisted [`ChunkBitmap`] and optional `.part` header CRC-32 from SQLite.
    pub async fn get_bitmap_with_crc(
        &self,
        task_id: TransferId,
    ) -> Result<Option<(ChunkBitmap, Option<u32>)>, StorageError> {
        loop {
            let seq_before = self.inner.flush_seq.load(Ordering::Acquire);
            if seq_before & 1 != 0 {
                tokio::task::yield_now().await;
                continue;
            }
            let db_row = self
                .inner
                .read_pool
                .query(move |conn| load_bitmap_row(conn, task_id))
                .await?;
            let overlay_bm = {
                let overlay = self.inner.overlay.read().unwrap_or_else(|p| p.into_inner());
                overlay.get(&task_id).map(|(_, bm)| bm.clone())
            };
            let seq_after = self.inner.flush_seq.load(Ordering::Acquire);
            if seq_before != seq_after {
                continue;
            }
            if let Some(bm) = overlay_bm {
                let crc = db_row.and_then(|(_, c)| c);
                return Ok(Some((bm, crc)));
            }
            return Ok(db_row);
        }
    }

    /// Resets a task's chunk bitmap and header CRC-32 to empty.
    pub async fn reset_bitmap(
        &self,
        task_id: TransferId,
        total_size: u64,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let _ns_guard = self.inner.ns_sync.read().await;
        let _task_guard = self.inner.task_shard_lock(task_id).lock().await;
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::ResetBitmap {
                task_id,
                total_size,
                now_ms,
                reply,
            })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Explicitly records a transfer history entry.
    pub async fn record_history(&self, entry: TransferHistoryEntry) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::RecordHistory { entry, reply })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Queries recent transfer history entries for a namespace.
    pub async fn query_history(
        &self,
        namespace: &Namespace,
        limit: usize,
    ) -> Result<Vec<TransferHistoryEntry>, StorageError> {
        let ns_str = namespace.to_string();
        let limit_i64 = i64::try_from(limit.min(10_000)).unwrap_or(10_000);
        self.inner
            .read_pool
            .query(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, task_id, namespace, kind, final_state, destination,
                            total_bytes, duration_ms, completed_at_ms, error_summary
                     FROM transfer_history
                     WHERE namespace = ?1
                     ORDER BY completed_at_ms DESC, id DESC
                     LIMIT ?2;",
                )?;
                let rows = stmt.query_map(params![ns_str, limit_i64], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, i64>(8)?,
                        r.get::<_, Option<String>>(9)?,
                    ))
                })?;
                let mut out = Vec::new();
                for item in rows {
                    let r = item?;
                    let final_state = transfer_state_from_str(&r.4)?;
                    let kind: TransferKind = transfer_kind_from_str(&r.3)?;
                    out.push(TransferHistoryEntry {
                        id: r.0,
                        task_id: r.1.parse()?,
                        namespace: Namespace::new(&r.2)?,
                        kind,
                        final_state,
                        destination: r.5.map(PathBuf::from),
                        total_bytes: i64_to_u64(r.6, "total_bytes")?,
                        duration_ms: r.7,
                        completed_at_ms: r.8,
                        error_summary: r.9,
                    });
                }
                Ok(out)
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
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::UpsertPeers {
                namespace: namespace.clone(),
                peers: peers.to_vec(),
                now_ms,
                reply,
            })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Lists cached peers for a namespace.
    pub async fn list_peers(
        &self,
        namespace: &Namespace,
    ) -> Result<Vec<CachedPeerRecord>, StorageError> {
        let ns_str = namespace.to_string();
        self.inner
            .read_pool
            .query(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT peer_kind, peer_id, access_hash, bot, is_self,
                            username, title, phone, contacts_hash
                     FROM peer_cache WHERE namespace = ?1
                     ORDER BY peer_kind ASC, peer_id ASC;",
                )?;
                let rows = stmt.query_map(params![ns_str], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, Option<i64>>(8)?,
                    ))
                })?;
                let mut out = Vec::new();
                for item in rows {
                    let r = item?;
                    out.push(CachedPeerRecord {
                        kind: peer_kind_from_str(&r.0)?,
                        id: r.1,
                        access_hash: r.2,
                        bot: r.3.map(|v| v != 0),
                        is_self: r.4.map(|v| v != 0),
                        username: r.5,
                        title: r.6,
                        phone: r.7,
                        contacts_hash: r.8,
                    });
                }
                Ok(out)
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
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::SaveDcEndpoints {
                namespace: namespace.clone(),
                endpoints: endpoints.to_vec(),
                now_ms,
                reply,
            })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Lists non-secret DC endpoint mappings for a namespace.
    pub async fn list_dc_endpoints(
        &self,
        namespace: &Namespace,
    ) -> Result<Vec<DcEndpointRecord>, StorageError> {
        let ns_str = namespace.to_string();
        self.inner
            .read_pool
            .query(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT dc_id, ipv4, ipv6, media_only_addr, cdn_addr
                     FROM dc_endpoints WHERE namespace = ?1 ORDER BY dc_id ASC;",
                )?;
                let rows = stmt.query_map(params![ns_str], |r| {
                    Ok(DcEndpointRecord {
                        dc_id: r.get(0)?,
                        ipv4: r.get(1)?,
                        ipv6: r.get(2)?,
                        media_only_addr: r.get(3)?,
                        cdn_addr: r.get(4)?,
                    })
                })?;
                let mut out = Vec::new();
                for item in rows {
                    out.push(item?);
                }
                Ok(out)
            })
            .await
    }

    /// Saves MTProto updates state and per-channel `pts` state for a namespace.
    pub async fn save_updates_state(
        &self,
        namespace: &Namespace,
        state: &SnapshotUpdatesState,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::SaveUpdatesState {
                namespace: namespace.clone(),
                state: state.clone(),
                now_ms,
                reply,
            })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Loads MTProto updates state and channel `pts` for a namespace.
    pub async fn load_updates_state(
        &self,
        namespace: &Namespace,
    ) -> Result<Option<SnapshotUpdatesState>, StorageError> {
        let ns_str = namespace.to_string();
        self.inner
            .read_pool
            .query(move |conn| {
                let base: Option<(i32, i32, i32, i32)> = conn
                    .query_row(
                        "SELECT pts, qts, date, seq FROM updates_state WHERE namespace = ?1;",
                        params![ns_str],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?;
                let mut stmt = conn.prepare(
                    "SELECT channel_id, pts FROM channel_updates_state WHERE namespace = ?1 ORDER BY channel_id ASC;",
                )?;
                let ch_rows = stmt.query_map(params![ns_str], |r| {
                    Ok(SnapshotChannelState {
                        id: r.get(0)?,
                        pts: r.get(1)?,
                    })
                })?;
                let mut channels = Vec::new();
                for item in ch_rows {
                    channels.push(item?);
                }
                if let Some((pts, qts, date, seq)) = base {
                    Ok(Some(SnapshotUpdatesState {
                        pts,
                        qts,
                        date,
                        seq,
                        channels,
                    }))
                } else if !channels.is_empty() {
                    Ok(Some(SnapshotUpdatesState {
                        channels,
                        ..SnapshotUpdatesState::default()
                    }))
                } else {
                    Ok(None)
                }
            })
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
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::SaveConfigAudit {
                namespace: namespace.clone(),
                summary,
                now_ms,
                reply,
            })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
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
            .query(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, namespace, changed_at_ms, summary_json
                     FROM config_audit WHERE namespace = ?1
                     ORDER BY changed_at_ms DESC, id DESC LIMIT ?2;",
                )?;
                let rows = stmt.query_map(params![ns_str, limit_i64], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                let mut out = Vec::new();
                for item in rows {
                    let r = item?;
                    out.push(ConfigAuditEntry {
                        id: r.0,
                        namespace: Namespace::new(&r.1)?,
                        changed_at_ms: r.2,
                        summary_json: r.3,
                    });
                }
                Ok(out)
            })
            .await
    }

    /// Stores an arbitrary non-secret JSON metadata blob under `key`.
    pub async fn save_app_metadata(
        &self,
        key: &str,
        value_json: &str,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::SaveAppMetadata {
                key: key.to_string(),
                value_json: value_json.to_string(),
                now_ms,
                reply,
            })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Loads an `app_metadata` entry by key.
    pub async fn get_app_metadata(&self, key: &str) -> Result<Option<String>, StorageError> {
        let key_str = key.to_string();
        self.inner
            .read_pool
            .query(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT value_json FROM app_metadata WHERE key = ?1;",
                        params![key_str],
                        |r| r.get(0),
                    )
                    .optional()?)
            })
            .await
    }

    /// Persists non-secret legacy KV extras and `resume:<sha256>` provenance records.
    pub async fn save_legacy_extras(
        &self,
        namespace: &Namespace,
        extras: &[(String, Vec<u8>)],
        resume_entries: &[(String, String)],
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::SaveLegacyExtras {
                namespace: namespace.clone(),
                extras: extras.to_vec(),
                resume_entries: resume_entries.to_vec(),
                now_ms,
                reply,
            })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Loads stored non-secret legacy KV extras and `resume:<sha256>` entries for `namespace`.
    pub async fn load_legacy_extras(
        &self,
        namespace: &Namespace,
    ) -> Result<(Vec<(String, Vec<u8>)>, Vec<(String, String)>), StorageError> {
        let ns_str = namespace.to_string();
        self.inner
            .read_pool
            .query(move |conn| {
                let mut extras = Vec::new();
                {
                    let mut stmt = conn.prepare(
                        "SELECT kv_key, kv_value FROM legacy_kv_extras WHERE namespace = ?1 ORDER BY kv_key ASC;",
                    )?;
                    let rows = stmt.query_map(params![ns_str], |r| Ok((r.get(0)?, r.get(1)?)))?;
                    for item in rows {
                        extras.push(item?);
                    }
                }
                let mut resumes = Vec::new();
                {
                    let mut stmt = conn.prepare(
                        "SELECT fingerprint, indices_json FROM legacy_resume WHERE namespace = ?1 ORDER BY fingerprint ASC;",
                    )?;
                    let rows = stmt.query_map(params![ns_str], |r| Ok((r.get(0)?, r.get(1)?)))?;
                    for item in rows {
                        resumes.push(item?);
                    }
                }
                Ok((extras, resumes))
            })
            .await
    }

    pub(crate) async fn save_session_split_atomic(
        &self,
        namespace: &Namespace,
        session: PreparedSessionMeta,
        peers: Vec<CachedPeerRecord>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::SaveSessionSplit {
                namespace: namespace.clone(),
                session,
                peers,
                now_ms,
                reply,
            })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    pub(crate) async fn import_prepared_atomic(
        &self,
        items: Vec<PreparedNamespaceImport>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::ImportPrepared {
                items,
                now_ms,
                reply,
            })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Runs `PRAGMA integrity_check` on the database.
    pub async fn integrity_check(&self) -> Result<String, StorageError> {
        self.inner.read_pool.query(verify_integrity).await
    }

    /// Queries the active SQLite `PRAGMA journal_mode`.
    pub async fn journal_mode(&self) -> Result<String, StorageError> {
        self.inner
            .read_pool
            .query(|conn| {
                let mode: String = conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
                Ok(mode)
            })
            .await
    }

    /// Queries the SQLite `PRAGMA user_version`.
    pub async fn schema_version(&self) -> Result<u32, StorageError> {
        self.inner
            .read_pool
            .query(|conn| {
                let v: u32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
                Ok(v)
            })
            .await
    }

    /// Flushes all pending batched chunk bitmap writes to SQLite immediately.
    pub async fn flush(&self) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::Flush { reply })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Flushes pending writes and executes `PRAGMA wal_checkpoint(TRUNCATE)`.
    pub async fn checkpoint_truncate(&self) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::CheckpointTruncate { reply })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
    }

    /// Reconciles active/interrupted tasks and `.part` staging files against SQLite bitmaps on startup.
    pub async fn reconcile_on_startup(&self, now_ms: i64) -> Result<ReconcileReport, StorageError> {
        reconcile_storage(self, now_ms).await
    }

    /// Gracefully flushes all pending writes, checkpoints WAL (`TRUNCATE`), enforces `0o600` on
    /// database files, and shuts down the writer actor.
    pub async fn shutdown(self) -> Result<(), StorageError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .writer_tx
            .send(WriteCommand::Shutdown { reply })
            .await
            .map_err(|_| StorageError::ActorClosed)?;
        rx.await.map_err(|_| StorageError::ActorClosed)?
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

struct NamespaceRawRow {
    namespace: String,
    app_kind: String,
    api_id: Option<i32>,
    home_dc: i32,
    user_id: Option<i64>,
    username: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    is_bot: i64,
    secret_ref: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

fn row_to_namespace_raw(r: &rusqlite::Row<'_>) -> rusqlite::Result<NamespaceRawRow> {
    Ok(NamespaceRawRow {
        namespace: r.get(0)?,
        app_kind: r.get(1)?,
        api_id: r.get(2)?,
        home_dc: r.get(3)?,
        user_id: r.get(4)?,
        username: r.get(5)?,
        first_name: r.get(6)?,
        last_name: r.get(7)?,
        is_bot: r.get(8)?,
        secret_ref: r.get(9)?,
        created_at_ms: r.get(10)?,
        updated_at_ms: r.get(11)?,
    })
}

fn raw_to_namespace_record(r: NamespaceRawRow) -> Result<NamespaceRecord, StorageError> {
    Ok(NamespaceRecord {
        namespace: Namespace::new(&r.namespace)?,
        app_kind: r.app_kind,
        api_id: r.api_id,
        home_dc: r.home_dc,
        user_id: r.user_id,
        username: r.username,
        first_name: r.first_name,
        last_name: r.last_name,
        is_bot: r.is_bot != 0,
        secret_ref: r.secret_ref,
        created_at_ms: r.created_at_ms,
        updated_at_ms: r.updated_at_ms,
    })
}
