mod actor;
mod session;
mod tasks;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rusqlite::{Connection, Transaction, TransactionBehavior};
use tdl_core::{ChunkBitmap, Namespace, TransferId};
use tdl_protocol::SnapshotUpdatesState;
use tokio::sync::oneshot;

use crate::error::StorageError;
use crate::models::{CachedPeerRecord, DcEndpointRecord, NamespaceRecord};

pub(crate) use actor::{enforce_sidecar_permissions_or_warn, run_writer_actor};
pub(crate) use session::{
    backfill_profile_tx, delete_app_metadata_tx, delete_namespace_tx, import_prepared_tx,
    save_app_metadata_tx, save_dc_endpoints_tx, save_session_split_tx, upsert_namespace_profile_tx,
    upsert_peers_tx,
};
pub(crate) use tasks::{
    claim_task_running_tx, reconcile_task_tx, reset_bitmap_tx, transition_task,
    update_task_destination_tx, update_task_media_tx, upsert_task_tx,
};

#[derive(Debug)]
pub(crate) struct OverlayEntry {
    // One slot per queued operation, including uploads without a checksum.
    pub(crate) checks: VecDeque<Option<crate::chunk_checks::ChunkCheck>>,
    pub(crate) bitmap: ChunkBitmap,
    pub(crate) part_header_crc32: Option<u32>,
}

impl OverlayEntry {
    pub(crate) fn mark(&mut self, update: &ChunkDoneUpdate) {
        if update.apply(&mut self.bitmap, &mut self.part_header_crc32) {
            // Older commands still need to be acknowledged in queue order.
            self.checks.iter_mut().for_each(|check| *check = None);
        }
        self.checks.push_back(update.check());
    }
}

pub(crate) type OverlayMap = Arc<RwLock<HashMap<TransferId, OverlayEntry>>>;

pub(crate) type ImmediateWriteFn =
    Box<dyn FnOnce(Result<(&mut Connection, &WriterConfig, &mut bool), StorageError>) + Send>;

pub(super) struct SeqGuard<'a>(&'a AtomicU64);

impl<'a> SeqGuard<'a> {
    pub(super) fn begin(seq: &'a AtomicU64) -> Self {
        seq.fetch_add(1, Ordering::Release);
        Self(seq)
    }
}

impl Drop for SeqGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Release);
    }
}

pub(crate) fn with_immediate_tx<T>(
    conn: &mut Connection,
    f: impl FnOnce(&Transaction<'_>) -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}

#[derive(Debug, Default)]
pub(crate) struct AtomicMetrics {
    pub(crate) total_writes: AtomicU64,
    pub(crate) total_bitmap_flushes: AtomicU64,
    pub(crate) wal_checkpoint_count: AtomicU64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionWrite {
    Refresh,
    Login,
    Restore,
}

impl SessionWrite {
    pub(crate) fn check_occupied(self, ns: &Namespace, occupied: bool) -> Result<(), StorageError> {
        if self == Self::Login && occupied {
            return Err(tdl_core::CoreError::InvalidConfig(format!(
                "namespace '{ns}' is already signed in; use `-n <other-namespace>` to add another account or `tdln logout` first"
            ))
            .into());
        }
        Ok(())
    }
}

/// Metadata sent to the SQLite writer. Credential material stays in the secret store.
pub(crate) struct PreparedSession {
    pub(crate) record: NamespaceRecord,
    pub(crate) mode: SessionWrite,
    pub(crate) prior_keys: crate::secrets::PriorAuthKeys,
    pub(crate) dc_endpoints: Vec<DcEndpointRecord>,
    pub(crate) peers: Vec<CachedPeerRecord>,
    pub(crate) updates_state: Option<SnapshotUpdatesState>,
}

pub(crate) struct ChunkDoneUpdate {
    pub(crate) task_id: TransferId,
    pub(crate) total_size: u64,
    pub(crate) offset: u64,
    pub(crate) len: u64,
    pub(crate) chunk_crc32: Option<u32>,
    pub(crate) part_header_crc32: Option<u32>,
    pub(crate) now_ms: i64,
}

impl ChunkDoneUpdate {
    /// The reader overlay and the pending database write must see the same progress.
    /// A different total starts a new bitmap and invalidates all its old checks.
    fn apply(&self, bitmap: &mut ChunkBitmap, header: &mut Option<u32>) -> bool {
        let resized = bitmap.total_size() != self.total_size;
        if resized {
            *bitmap = ChunkBitmap::new(self.total_size);
        }
        if resized || self.part_header_crc32.is_some() {
            *header = self.part_header_crc32;
        }
        bitmap.mark_range_done(self.offset, self.len);
        resized
    }
}

pub(crate) const APP_METADATA_UPSERT_SQL: &str =
    "INSERT INTO app_metadata (key, value_json, updated_at_ms)
     VALUES (?1, ?2, ?3)
     ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json,
                                   updated_at_ms = excluded.updated_at_ms;";

/// For required writes only. A trigger may skip a row without raising a SQLite error.
pub(crate) fn require_one_row(changed: usize) -> rusqlite::Result<()> {
    match changed {
        1 => Ok(()),
        count => Err(rusqlite::Error::StatementChangedRows(count)),
    }
}

/// Bind ?7 to true when a resize invalidated the old header, even if the final size matches.
pub(super) const CHUNK_BITMAP_UPSERT_SQL: &str =
    "INSERT INTO chunk_bitmaps (task_id, total_size, completed_bytes, compact_ranges, part_header_crc32, updated_at_ms)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
     ON CONFLICT(task_id) DO UPDATE SET
         total_size = excluded.total_size,
         completed_bytes = excluded.completed_bytes,
         compact_ranges = excluded.compact_ranges,
         part_header_crc32 = COALESCE(
             excluded.part_header_crc32,
             CASE
                 WHEN NOT ?7 AND excluded.completed_bytes > 0
                  AND excluded.total_size = chunk_bitmaps.total_size
                 THEN chunk_bitmaps.part_header_crc32
             END
         ),
         updated_at_ms = excluded.updated_at_ms;";

/// Append-only transfer-history row written when a task reaches a terminal state.
pub(super) const TRANSFER_HISTORY_INSERT_SQL: &str = "INSERT INTO transfer_history (
         task_id, namespace, kind, final_state, destination, total_bytes,
         duration_ms, completed_at_ms, error_summary
     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9);";

pub(crate) enum WriteCommand {
    MarkChunkDone(ChunkDoneUpdate),
    Immediate(ImmediateWriteFn),
    Flush {
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    Shutdown {
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
}

pub(crate) struct WriterConfig {
    pub(crate) db_path: PathBuf,
    pub(crate) flush_interval: Duration,
    pub(crate) flush_batch_size: usize,
    pub(crate) overlay: OverlayMap,
    pub(crate) flush_seq: Arc<AtomicU64>,
    pub(crate) metrics: Arc<AtomicMetrics>,
}
