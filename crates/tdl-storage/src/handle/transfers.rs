use std::collections::{HashMap, HashSet};

use tdl_core::{ChunkBitmap, Namespace, TransferId, TransferState, TransferTask};

use super::StorageHandle;
use crate::error::StorageError;
use crate::models::{TransferHistoryEntry, transfer_state_to_str};
use crate::queries::{
    load_bitmap_row, load_task_row, query_list_tasks, query_tasks_by_ids, query_transfer_history,
};
use crate::writer::WriteCommand;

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
        self.send_write(|reply| WriteCommand::UpsertTask {
            task: Box::new(task.clone()),
            part_header_crc32,
            reply,
        })
        .await
    }

    /// Loads a [`TransferTask`] by ID, merging any uncommitted dirty bitmap from the overlay.
    pub async fn get_task(&self, id: TransferId) -> Result<Option<TransferTask>, StorageError> {
        self.read_consistent(
            || move |conn| load_task_row(conn, id),
            |mut task, overlay| {
                if let (Some(t), Some((_, bm))) = (task.as_mut(), overlay.get(&id))
                    && bm.total_size() == t.bitmap.total_size()
                {
                    t.bitmap = bm.clone();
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
        let unique_ids: Vec<TransferId> = {
            let mut seen = HashSet::with_capacity(ids.len());
            ids.iter().copied().filter(|id| seen.insert(*id)).collect()
        };
        let id_strings: Vec<String> = unique_ids.iter().map(ToString::to_string).collect();
        self.read_consistent(
            || {
                let ids_clone = id_strings.clone();
                move |conn| query_tasks_by_ids(conn, &ids_clone)
            },
            |mut tasks, overlay| {
                for id in &unique_ids {
                    if let (Some(t), Some((_, bm))) = (tasks.get_mut(id), overlay.get(id))
                        && bm.total_size() == t.bitmap.total_size()
                    {
                        t.bitmap = bm.clone();
                    }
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
        let state_filter = state.map(|s| transfer_state_to_str(s).to_string());
        self.read_consistent(
            || {
                let ns_q = ns_filter.clone();
                let st_q = state_filter.clone();
                move |conn| query_list_tasks(conn, ns_q.as_deref(), st_q.as_deref())
            },
            |mut tasks, overlay| {
                for t in &mut tasks {
                    if let Some((_, bm)) = overlay.get(&t.id)
                        && bm.total_size() == t.bitmap.total_size()
                    {
                        t.bitmap = bm.clone();
                    }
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
        let clear_error = last_error.is_none()
            && matches!(
                next,
                TransferState::Queued | TransferState::Running | TransferState::Completed
            );
        self.send_write(|reply| WriteCommand::UpdateTaskState {
            id,
            next,
            last_error,
            clear_error,
            rate_limit_until_ms,
            now_ms,
            reply,
        })
        .await
    }

    /// Deletes a transfer task and its chunk bitmap.
    pub async fn delete_task(&self, id: TransferId) -> Result<(), StorageError> {
        let _ns_guard = self.inner.ns_sync.read().await;
        let _task_guard = self.inner.task_shard_lock(id).lock().await;
        self.send_write(|reply| WriteCommand::DeleteTask { id, reply })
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
        self.send_write(|reply| WriteCommand::ResetBitmap {
            task_id,
            total_size,
            now_ms,
            reply,
        })
        .await
    }

    /// Explicitly records a transfer history entry.
    pub async fn record_history(&self, entry: TransferHistoryEntry) -> Result<(), StorageError> {
        self.send_write(|reply| WriteCommand::RecordHistory { entry, reply })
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
