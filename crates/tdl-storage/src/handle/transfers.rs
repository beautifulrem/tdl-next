use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tdl_core::{ChunkBitmap, MediaDescriptor, Namespace, TransferId, TransferState, TransferTask};

use super::StorageHandle;
use crate::error::StorageError;
use crate::models::{
    TaskClaimOutcome, TaskClaimSpec, TaskStateUpdateOutcome, TransferHistoryEntry,
};
use crate::queries::{
    TaskFilter, load_bitmap_row, load_task_row, query_list_tasks, query_tasks_by_ids,
    query_transfer_history,
};
use crate::writer::{
    ChunkDoneUpdate, OverlayEntry, WriteCommand, claim_task_running_tx, reset_bitmap_tx,
    transition_task, update_task_destination_tx, update_task_media_tx, upsert_task_tx,
    with_immediate_tx,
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
        self.upsert_task_with_checks(task, part_header_crc32, crate::StreamChecks::default())
            .await
    }

    /// Store the observed length, completed bitmap and verified ranges atomically.
    pub async fn upsert_task_with_checks(
        &self,
        task: &TransferTask,
        part_header_crc32: Option<u32>,
        checks: crate::StreamChecks,
    ) -> Result<(), StorageError> {
        let _guards = self.inner.lock_task(task.id).await;
        let task = task.clone();
        self.run_write(move |conn, cfg| {
            upsert_task_tx(conn, &task, part_header_crc32, &checks.0, cfg)
        })
        .await
    }

    /// Atomically validates ownership/active/terminal rules, transitions `spec.task` to
    /// [`TransferState::Running`], and persists `tasks`, `chunk_bitmaps`, and any optional
    /// `app_metadata` update inside a single `BEGIN IMMEDIATE` transaction.
    pub async fn claim_task_running(
        &self,
        spec: TaskClaimSpec,
    ) -> Result<TaskClaimOutcome, StorageError> {
        self.claim_task_running_with_receipt(spec, None).await
    }

    /// The writer sends a receipt only after this claim commits. It can reach
    /// the task's cleanup guard even when the caller drops the response future.
    pub async fn claim_task_running_with_receipt(
        &self,
        spec: TaskClaimSpec,
        receipt: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<TaskClaimOutcome, StorageError> {
        let _guards = self.inner.lock_task(spec.task.id).await;
        self.run_write(move |conn, cfg| {
            let outcome = claim_task_running_tx(conn, spec, cfg)?;
            if matches!(outcome, TaskClaimOutcome::Claimed { .. })
                && let Some(receipt) = receipt
            {
                let _ = receipt.send(());
            }
            Ok(outcome)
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

    /// Download outputs that could be mistaken for staging files. Include
    /// completed history and losslessly encoded paths, without decoding tasks.
    pub async fn other_part_destinations(
        &self,
        id: TransferId,
    ) -> Result<Vec<std::path::PathBuf>, StorageError> {
        self.inner
            .read_pool
            .query(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT destination FROM tasks
                 WHERE kind = 'download' AND id != ?1
                   AND (destination LIKE '%.part' OR instr(destination, char(0)) = 1)
                 UNION
                 SELECT destination FROM transfer_history
                 WHERE kind = 'download' AND final_state = 'completed' AND task_id != ?1
                   AND (destination LIKE '%.part' OR instr(destination, char(0)) = 1)",
                )?;
                let mut rows = stmt.query([id.to_string()])?;
                let mut paths = Vec::new();
                while let Some(row) = rows.next()? {
                    paths.push(crate::decode_path(&row.get::<_, String>(0)?)?);
                }
                Ok(paths)
            })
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
        let filter = state.map_or(TaskFilter::All, |st| TaskFilter::State(st.as_str()));
        self.filtered_tasks(namespace, filter).await
    }

    /// Load the live queue without fetching or decoding completed and canceled rows.
    pub async fn list_unfinished_tasks(
        &self,
        namespace: Option<&Namespace>,
    ) -> Result<Vec<TransferTask>, StorageError> {
        self.filtered_tasks(namespace, TaskFilter::Unfinished).await
    }

    /// Checked downloads with all bytes recorded, pending publication or acknowledgement.
    pub async fn checked_publications(
        &self,
        namespace: &Namespace,
    ) -> Result<Vec<TransferTask>, StorageError> {
        self.filtered_tasks(Some(namespace), TaskFilter::CheckedPublications)
            .await
    }

    async fn filtered_tasks(
        &self,
        namespace: Option<&Namespace>,
        filter: TaskFilter,
    ) -> Result<Vec<TransferTask>, StorageError> {
        let ns_filter = namespace.map(|n| n.as_str().to_string());
        self.read_consistent(
            || {
                let ns_q = ns_filter.clone();
                move |conn| query_list_tasks(conn, ns_q.as_deref(), filter)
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
        self.write_task(id, move |tx, task| {
            transition_task(
                tx,
                task,
                &via,
                next,
                last_error,
                rate_limit_until_ms,
                now_ms,
            )
        })
        .await
    }

    /// Like [`Self::update_task_state_via`], but verifies inside `BEGIN IMMEDIATE` that the
    /// persisted row is still in `expected_from`, returning [`TaskStateUpdateOutcome::StateMismatch`]
    /// without mutating if another worker/process transitioned the task concurrently.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors update_task_state_via with the expected persisted state precondition"
    )]
    pub async fn update_task_state_if(
        &self,
        id: TransferId,
        expected_from: TransferState,
        via: &[TransferState],
        next: TransferState,
        last_error: Option<String>,
        rate_limit_until_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<TaskStateUpdateOutcome, StorageError> {
        let via = via.to_vec();
        self.write_task(id, move |tx, task| {
            if task.state != expected_from {
                return Ok(TaskStateUpdateOutcome::StateMismatch(task.state));
            }
            let updated = transition_task(
                tx,
                task,
                &via,
                next,
                last_error,
                rate_limit_until_ms,
                now_ms,
            )?;
            Ok(TaskStateUpdateOutcome::Updated(Box::new(updated)))
        })
        .await
    }

    /// Load the current row under the same write lock used for the transition.
    async fn write_task<T: Send + 'static>(
        &self,
        id: TransferId,
        change: impl FnOnce(&rusqlite::Transaction<'_>, TransferTask) -> Result<T, StorageError>
        + Send
        + 'static,
    ) -> Result<T, StorageError> {
        self.run_write(move |conn, _| {
            with_immediate_tx(conn, |tx| {
                let task = load_task_row(tx, id)?
                    .ok_or_else(|| StorageError::Sqlite(format!("task '{id}' not found")))?;
                change(tx, task)
            })
        })
        .await
    }

    /// Replaces a task's media descriptor and total size, and its `.part` header CRC-32 when
    /// `part_header_crc32` is `Some`.
    ///
    /// Unlike [`Self::upsert_task`] this leaves the state, attempt, rate-limit deadline, last error
    /// and same-size progress alone. A task that no longer exists is skipped.
    /// Use [`Self::replace_download_payload`] if the file itself changed.
    pub async fn update_task_media(
        &self,
        id: TransferId,
        media: &MediaDescriptor,
        total_size: u64,
        part_header_crc32: Option<u32>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let _guards = self.inner.lock_task(id).await;
        let media = media.clone();
        self.run_write(move |conn, cfg| {
            update_task_media_tx(conn, id, &media, total_size, part_header_crc32, now_ms, cfg)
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
        self.queue_chunk(ChunkDoneUpdate {
            task_id,
            total_size,
            offset,
            len,
            chunk_crc32: None,
            part_header_crc32,
            now_ms,
        })
        .await
    }

    /// Record a successful positional write and its checksum in the same bitmap batch.
    pub async fn mark_download_chunk_done(
        &self,
        task_id: TransferId,
        total_size: u64,
        offset: u64,
        bytes: &[u8],
        part_header_crc32: Option<u32>,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let len = bytes.len() as u64;
        if !crate::chunk_checks::valid_chunk_len(len) || len > total_size.saturating_sub(offset) {
            return Err(tdl_core::CoreError::InvalidChunkSpec(format!(
                "invalid download checksum range at offset {offset} with length {len} for {total_size} bytes"
            )).into());
        }
        self.queue_chunk(ChunkDoneUpdate {
            task_id,
            total_size,
            offset,
            len,
            chunk_crc32: Some(crc32fast::hash(bytes)),
            part_header_crc32,
            now_ms,
        })
        .await
    }

    async fn queue_chunk(&self, update: ChunkDoneUpdate) -> Result<(), StorageError> {
        let ChunkDoneUpdate {
            task_id,
            total_size,
            ..
        } = update;
        let _guards = self.inner.lock_task(task_id).await;

        let lock_overlay = || {
            self.inner
                .overlay
                .write()
                .unwrap_or_else(|p| p.into_inner())
        };

        // Never hold a `writer_tx` permit across `read_pool.query(...).await`: paired secret
        // writes hold a blocking thread while sending to `writer_tx`, so reserving before
        // `spawn_blocking` can AB-BA deadlock with Tokio's blocking pool.
        let mut seeded: Option<(ChunkBitmap, Option<u32>)> = None;
        loop {
            let needs_seed = seeded.is_none() && !lock_overlay().contains_key(&task_id);
            if needs_seed {
                let row = self
                    .inner
                    .read_pool
                    .query(move |conn| load_bitmap_row(conn, task_id))
                    .await?
                    .unwrap_or_else(|| (ChunkBitmap::new(total_size), None));
                seeded = Some(row);
            }

            let permit = self
                .inner
                .writer_tx
                .reserve()
                .await
                .map_err(|_| StorageError::ActorClosed)?;

            let mut overlay = lock_overlay();
            if let Some(entry) = overlay.get_mut(&task_id) {
                entry.mark(&update);
            } else if let Some((seeded_bm, seeded_crc)) = seeded.take() {
                let mut entry = OverlayEntry {
                    checks: Default::default(),
                    bitmap: seeded_bm,
                    part_header_crc32: seeded_crc,
                };
                entry.mark(&update);
                overlay.insert(task_id, entry);
            } else {
                // Entry flushed while awaiting `reserve()`; drop `permit` and seed from SQLite.
                drop(overlay);
                drop(permit);
                continue;
            }
            drop(overlay);

            permit.send(WriteCommand::MarkChunkDone(update));
            return Ok(());
        }
    }

    /// Returns the latest [`ChunkBitmap`] for `task_id` (checking uncommitted overlay first).
    pub async fn get_resume_bitmap(
        &self,
        task_id: TransferId,
    ) -> Result<Option<ChunkBitmap>, StorageError> {
        self.get_bitmap_with_crc(task_id)
            .await
            .map(|opt| opt.map(|(bm, _)| bm))
    }

    /// Returns the persisted [`ChunkBitmap`] and optional `.part` header CRC-32 from SQLite
    /// (or the uncommitted overlay entry when chunks have not flushed yet).
    pub async fn get_bitmap_with_crc(
        &self,
        task_id: TransferId,
    ) -> Result<Option<(ChunkBitmap, Option<u32>)>, StorageError> {
        let seq_before = self.inner.flush_seq.load(Ordering::Acquire);
        if seq_before & 1 == 0 {
            let guard = self.inner.overlay.read().unwrap_or_else(|p| p.into_inner());
            if let Some(entry) = guard.get(&task_id)
                && self.inner.flush_seq.load(Ordering::Acquire) == seq_before
            {
                return Ok(Some((entry.bitmap.clone(), entry.part_header_crc32)));
            }
        }
        self.read_consistent(
            || move |conn| load_bitmap_row(conn, task_id),
            |db_row, overlay| {
                overlay
                    .get(&task_id)
                    .map(|entry| (entry.bitmap.clone(), entry.part_header_crc32))
                    .or(db_row)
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
        let _guards = self.inner.lock_task(task_id).await;
        self.run_write(move |conn, cfg| {
            reset_bitmap_tx(conn, task_id, total_size, None, now_ms, cfg)
        })
        .await
    }

    /// Replace the media and discard all old checksums and progress in one transaction,
    /// including when the new payload happens to be the same size.
    pub async fn replace_download_payload(
        &self,
        id: TransferId,
        media: MediaDescriptor,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let _guards = self.inner.lock_task(id).await;
        self.run_write(move |conn, cfg| {
            reset_bitmap_tx(conn, id, media.size.unwrap_or(0), Some(&media), now_ms, cfg)
        })
        .await
    }

    /// Updates a task's `destination` path (and optionally resets its bitmap) without clobbering
    /// `media_json`, `attempt`, `state`, or (when `!reset_bitmap`) `part_header_crc32`.
    pub async fn update_task_destination(
        &self,
        task_id: TransferId,
        destination: Option<&std::path::Path>,
        reset_bitmap: bool,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let _guards = self.inner.lock_task(task_id).await;
        let destination = destination.map(std::path::Path::to_path_buf);
        self.run_write(move |conn, cfg| {
            update_task_destination_tx(
                conn,
                task_id,
                destination.as_deref(),
                reset_bitmap,
                now_ms,
                cfg,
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

/// Replaces the stored bitmap with the newer in-flight overlay bitmap.
fn apply_overlay_bitmap(task: &mut TransferTask, overlay: &HashMap<TransferId, OverlayEntry>) {
    if let Some(entry) = overlay.get(&task.id) {
        task.bitmap = entry.bitmap.clone();
    }
}
