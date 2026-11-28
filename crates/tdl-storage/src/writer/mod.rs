mod actor;
mod dispatch;
mod session;
mod tasks;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tdl_core::{ChunkBitmap, Namespace, TransferId, TransferState, TransferTask};
use tdl_protocol::SnapshotUpdatesState;
use tokio::sync::oneshot;

use crate::error::StorageError;
use crate::models::{
    CachedPeerRecord, DcEndpointRecord, NamespaceRecord, RedactedConfigSummary,
    TransferHistoryEntry,
};

pub(crate) use actor::run_writer_actor;

pub(crate) type OverlayMap = Arc<RwLock<HashMap<TransferId, (usize, ChunkBitmap)>>>;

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

#[derive(Debug, Default)]
pub(crate) struct AtomicMetrics {
    pub(crate) total_writes: AtomicU64,
    pub(crate) total_bitmap_flushes: AtomicU64,
    pub(crate) total_bitmap_batches: AtomicU64,
    pub(crate) wal_checkpoint_count: AtomicU64,
}

pub(crate) struct PreparedSessionMeta {
    pub(crate) app_kind: String,
    pub(crate) api_id: Option<i32>,
    pub(crate) home_dc: i32,
    pub(crate) user_id: Option<i64>,
    pub(crate) username: Option<String>,
    pub(crate) first_name: Option<String>,
    pub(crate) last_name: Option<String>,
    pub(crate) is_bot: bool,
    pub(crate) overwrite_profile_fields: bool,
    pub(crate) secret_ref: String,
    pub(crate) dc_endpoints: Vec<DcEndpointRecord>,
    pub(crate) updates_state: SnapshotUpdatesState,
}

pub(crate) struct PreparedNamespaceImport {
    pub(crate) namespace: Namespace,
    pub(crate) app_kind: String,
    pub(crate) api_id: Option<i32>,
    pub(crate) home_dc: i32,
    pub(crate) user_id: Option<i64>,
    pub(crate) username: Option<String>,
    pub(crate) first_name: Option<String>,
    pub(crate) last_name: Option<String>,
    pub(crate) is_bot: bool,
    pub(crate) session: Option<PreparedSessionMeta>,
    pub(crate) dc_endpoints: Vec<DcEndpointRecord>,
    pub(crate) peers: Vec<CachedPeerRecord>,
    pub(crate) updates_state: Option<SnapshotUpdatesState>,
}

pub(crate) enum WriteCommand {
    EnsureNamespace {
        namespace: Namespace,
        app_kind: String,
        api_id: Option<i32>,
        home_dc: i32,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    UpsertNamespaceProfile {
        record: NamespaceRecord,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    DeleteNamespace {
        namespace: Namespace,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    UpsertTask {
        task: Box<TransferTask>,
        part_header_crc32: Option<u32>,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    UpdateTaskState {
        id: TransferId,
        next: TransferState,
        last_error: Option<String>,
        clear_error: bool,
        rate_limit_until_ms: Option<i64>,
        now_ms: i64,
        reply: oneshot::Sender<Result<TransferTask, StorageError>>,
    },
    DeleteTask {
        id: TransferId,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    MarkChunkDone {
        task_id: TransferId,
        total_size: u64,
        offset: u64,
        len: u64,
        part_header_crc32: Option<u32>,
        now_ms: i64,
    },
    ResetBitmap {
        task_id: TransferId,
        total_size: u64,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    RecordHistory {
        entry: TransferHistoryEntry,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    UpsertPeers {
        namespace: Namespace,
        peers: Vec<CachedPeerRecord>,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    SaveDcEndpoints {
        namespace: Namespace,
        endpoints: Vec<DcEndpointRecord>,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    SaveUpdatesState {
        namespace: Namespace,
        state: SnapshotUpdatesState,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    SaveConfigAudit {
        namespace: Namespace,
        summary: RedactedConfigSummary,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    SaveAppMetadata {
        key: String,
        value_json: String,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    SaveSessionSplit {
        namespace: Namespace,
        session: PreparedSessionMeta,
        peers: Vec<CachedPeerRecord>,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    ImportPrepared {
        items: Vec<PreparedNamespaceImport>,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    Flush {
        reply: oneshot::Sender<Result<(), StorageError>>,
    },
    CheckpointTruncate {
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
