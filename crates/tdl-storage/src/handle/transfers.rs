use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tdl_core::{ChunkBitmap, MediaDescriptor, Namespace, TransferId, TransferState, TransferTask};

use super::StorageHandle;
use crate::error::StorageError;
use crate::models::TransferHistoryEntry;
use crate::queries::{
    load_bitmap_row, load_task_row, query_list_tasks, query_tasks_by_ids, query_transfer_history,
};
use crate::writer::{
    ChunkDoneUpdate, WriteCommand, reset_bitmap_tx, update_task_media_tx, update_task_state_tx,
    upsert_task_tx,
};

impl StorageHandle {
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
        let task = task.clone();
        self.run_write(move |conn, cfg| {
            upsert_task_tx(conn, &task, part_header_crc32, &cfg.overlay, &cfg.flush_seq)
        })
        .await
    }

    /// Loads a [`TransferTask`] by ID, merging any uncommitted dirty bitmap from the overlay.
    pub async fn get_task(&self, id: TransferId) -> Result<Option<TransferTask>, StorageError> {
        self.read_consistent(
            || move |conn| load_task_row(conn, id),
            |mut task, overlay| {
                if let Some(t) = task.as_mut() {
                    apply_overlay_bitmap(t, overlay);
                }
                task
            },
        )
        .await
    }

    /// Loads multiple [`TransferTask`]s by ID in batched queries, merging uncommitted overlay bitmaps.
    pub async fn get_tasks_by_ids(
        &self,
        ids: &[TransferId],
    ) -> Result<HashMap<TransferId, TransferTask>, StorageError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let id_strings = {
            let mut seen = HashSet::with_capacity(ids.len());
            Arc::new(
                ids.iter()
                    .filter(|&&id| seen.insert(id))
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
            )
        };
        self.read_consistent(
            || {
                let ids_clone = Arc::clone(&id_strings);
                move |conn| query_tasks_by_ids(conn, &ids_clone)
            },
            |mut tasks, overlay| {
                for t in tasks.values_mut() {
                    apply_overlay_bitmap(t, overlay);
                }
                tasks
            },
        )
        .await
    }

    /// Lists tasks optionally filtered by namespace and/or state, reflecting overlay bitmaps.
    pub async fn list_tasks(
        &self,
        namespace: Option<&Namespace>,
        state: Option<TransferState>,
    ) -> Result<Vec<TransferTask>, StorageError> {
        let ns_filter = namespace.map(|n| n.as_str().to_string());
        let state_filter = state.map(TransferState::as_str);
        self.read_consistent(
            || {
                let ns_q = ns_filter.clone();
                move |conn| query_list_tasks(conn, ns_q.as_deref(), state_filter)
            },
            |mut tasks, overlay| {
                for t in &mut tasks {
                    apply_overlay_bitmap(t, overlay);
                }
                tasks
            },
        )
        .await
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
        self.update_task_state_via(id, &[], next, last_error, rate_limit_until_ms, now_ms)
            .await
    }

    /// Like [`Self::update_task_state`], but first walks the task through each state in `via`,
    /// all in the same transaction, so a crash or a failed hop never leaves it in an intermediate
    /// state. Every hop must be a valid transition; `last_error`, `rate_limit_until_ms` and the
    /// transfer-history row apply to `next` only.
    pub async fn update_task_state_via(
        &self,
        id: TransferId,
        via: &[TransferState],
        next: TransferState,
        last_error: Option<String>,
        rate_limit_until_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<TransferTask, StorageError> {
        let via = via.to_vec();
        self.run_write(move |conn, _| {
            update_task_state_tx(
                conn,
                id,
                &via,
                next,
                last_error,
                rate_limit_until_ms,
                now_ms,
            )
        })
        .await
    }

    /// Replaces a task's media descriptor and total size, and its `.part` header CRC-32 when
    /// `part_header_crc32` is `Some`.
    ///
    /// Unlike [`Self::upsert_task`] this leaves the state, attempt, rate-limit deadline, last error
    /// and chunk bitmap alone, so it cannot undo a state change made concurrently by a transfer
    /// worker. A task that no longer exists is skipped.
    pub async fn update_task_media(
        &self,
        id: TransferId,
        media: &MediaDescriptor,
        total_size: u64,
        part_header_crc32: Option<u32>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let _ns_guard = self.inner.ns_sync.read().await;
        let _task_guard = self.inner.task_shard_lock(id).lock().await;
        let media = media.clone();
        self.run_write(move |conn, cfg| {
            update_task_media_tx(
                conn,
                id,
                &media,
                total_size,
                part_header_crc32,
                now_ms,
                &cfg.overlay,
                &cfg.flush_seq,
            )
        })
        .await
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

        // Records the range on an overlay entry, starting over if the size changed.
        let mark = |entry: &mut (usize, ChunkBitmap)| -> Result<(), StorageError> {
            if entry.1.total_size() != total_size {
                entry.1 = ChunkBitmap::new(total_size);
            }
            entry.1.mark_range_done(offset, len)?;
            entry.0 += 1;
            Ok(())
        };
        let lock_overlay = || {
            self.inner
                .overlay
                .write()
                .unwrap_or_else(|p| p.into_inner())
        };

        // The existence check and the mark share one lock: the writer may drop a flushed entry
        // as soon as the lock is released.
        let marked = match lock_overlay().get_mut(&task_id) {
            Some(entry) => {
                mark(entry)?;
                true
            }
            None => false,
        };
        if !marked {
            let seeded = match self
                .inner
                .read_pool
                .query(move |conn| load_bitmap_row(conn, task_id))
                .await?
            {
                Some((bm, _)) if bm.total_size() == total_size => bm,
                _ => ChunkBitmap::new(total_size),
            };
            mark(lock_overlay().entry(task_id).or_insert_with(|| (0, seeded)))?;
        }

        permit.send(WriteCommand::MarkChunkDone(ChunkDoneUpdate {
            task_id,
            total_size,
            offset,
            len,
            part_header_crc32,
            now_ms,
        }));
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
        self.read_consistent(
            || move |conn| load_bitmap_row(conn, task_id),
            |row, overlay| {
                overlay
                    .get(&task_id)
                    .map(|(_, bm)| bm.clone())
                    .or_else(|| row.map(|(bm, _)| bm))
            },
        )
        .await
    }

    /// Returns the persisted [`ChunkBitmap`] and optional `.part` header CRC-32 from SQLite.
    pub async fn get_bitmap_with_crc(
        &self,
        task_id: TransferId,
    ) -> Result<Option<(ChunkBitmap, Option<u32>)>, StorageError> {
        self.read_consistent(
            || move |conn| load_bitmap_row(conn, task_id),
            |db_row, overlay| {
                if let Some((_, bm)) = overlay.get(&task_id) {
                    let crc = db_row.and_then(|(_, c)| c);
                    Some((bm.clone(), crc))
                } else {
                    db_row
                }
            },
        )
        .await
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
        self.run_write(move |conn, cfg| {
            reset_bitmap_tx(
                conn,
                task_id,
                total_size,
                now_ms,
                &cfg.overlay,
                &cfg.flush_seq,
            )
        })
        .await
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
            .query(move |conn| query_transfer_history(conn, &ns_str, limit_i64))
            .await
    }
}

/// Replaces the stored bitmap with the in-flight overlay one when both describe the same size.
fn apply_overlay_bitmap(
    task: &mut TransferTask,
    overlay: &HashMap<TransferId, (usize, ChunkBitmap)>,
) {
    if let Some((_, bm)) = overlay.get(&task.id)
        && bm.total_size() == task.bitmap.total_size()
    {
        task.bitmap = bm.clone();
    }
}
