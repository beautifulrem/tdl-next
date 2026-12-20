use std::net::{AddrParseError, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tdl_core::{Namespace, TransferId, TransferKind, TransferState, TransferTask};
use tdl_protocol::{PeerIdKind, SnapshotPeer};

use crate::error::StorageError;

/// Configuration options for opening [`crate::StorageHandle`].
#[derive(Debug, Clone)]
pub struct StorageOptions {
    pub db_path: PathBuf,
    pub read_pool_size: usize,
    pub writer_queue_capacity: usize,
    pub bitmap_flush_interval: Duration,
    pub bitmap_flush_batch_size: usize,
}

impl StorageOptions {
    /// Creates default storage options pointing to `<data_dir>/tdln.sqlite`.
    pub fn in_data_dir(data_dir: &std::path::Path) -> Self {
        Self {
            db_path: data_dir.join("tdln.sqlite"),
            read_pool_size: 4,
            writer_queue_capacity: 1024,
            bitmap_flush_interval: Duration::from_millis(50),
            bitmap_flush_batch_size: 64,
        }
    }
}

/// Runtime observability counters for [`crate::StorageHandle`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageMetrics {
    pub pending_overlay_bitmaps: usize,
    pub total_writes: u64,
    pub total_bitmap_flushes: u64,
    pub wal_checkpoint_count: u64,
}

/// Identifies the session loaded by an engine or observed before a remote logout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRevision {
    pub(crate) namespace: Namespace,
    pub(crate) value: Option<String>,
}

pub(crate) fn revision_key(namespace: &Namespace) -> String {
    format!("session_revision:{namespace}")
}

/// Stored metadata for an account namespace (contains ZERO secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceRecord {
    pub namespace: Namespace,
    pub app_kind: String,
    pub api_id: Option<i32>,
    pub home_dc: i32,
    pub user_id: Option<i64>,
    pub username: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub is_bot: bool,
    pub secret_ref: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl NamespaceRecord {
    pub fn new(
        namespace: Namespace,
        app_kind: impl Into<String>,
        api_id: Option<i32>,
        home_dc: i32,
        now_ms: i64,
    ) -> Self {
        Self {
            namespace,
            app_kind: app_kind.into(),
            api_id,
            home_dc,
            user_id: None,
            username: None,
            first_name: None,
            last_name: None,
            is_bot: false,
            secret_ref: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        }
    }
}

/// Historical summary row for finished transfers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferHistoryEntry {
    pub id: i64,
    pub task_id: TransferId,
    pub namespace: Namespace,
    pub kind: TransferKind,
    pub final_state: TransferState,
    pub destination: Option<PathBuf>,
    pub total_bytes: u64,
    /// Elapsed time of the most recent run, including rate-limit waits.
    pub duration_ms: i64,
    pub completed_at_ms: i64,
    pub error_summary: Option<String>,
}

/// Cached Telegram peer entry persisted in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedPeerRecord {
    pub kind: PeerIdKind,
    pub id: i64,
    pub access_hash: Option<i64>,
    pub bot: Option<bool>,
    pub is_self: Option<bool>,
    pub username: Option<String>,
    pub title: Option<String>,
    pub phone: Option<String>,
    pub contacts_hash: Option<i64>,
}

impl From<&SnapshotPeer> for CachedPeerRecord {
    /// Keeps the session-level peer fields; the profile columns stay unknown (`None`).
    fn from(peer: &SnapshotPeer) -> Self {
        Self {
            kind: peer.kind,
            id: peer.id,
            access_hash: peer.access_hash,
            bot: peer.bot,
            is_self: peer.is_self,
            username: None,
            title: None,
            phone: None,
            contacts_hash: None,
        }
    }
}

/// Non-secret DC endpoint entry persisted in SQLite (`auth_key` is NEVER stored here).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DcEndpointRecord {
    pub dc_id: i32,
    pub ipv4: String,
    pub ipv6: String,
    pub media_only_addr: Option<String>,
    pub cdn_addr: Option<String>,
}

/// Socket addresses parsed out of a [`DcEndpointRecord`].
pub(crate) struct DcEndpointAddrs {
    pub(crate) ipv4: SocketAddrV4,
    pub(crate) ipv6: SocketAddrV6,
    pub(crate) media_only: Option<SocketAddr>,
    pub(crate) cdn: Option<SocketAddr>,
}

impl DcEndpointAddrs {
    /// Returns `true` when either primary socket address has a non-unspecified IP and non-zero port.
    pub(crate) fn has_primary_addr(&self) -> bool {
        (!self.ipv4.ip().is_unspecified() && self.ipv4.port() != 0)
            || (!self.ipv6.ip().is_unspecified() && self.ipv6.port() != 0)
    }
}

impl DcEndpointRecord {
    /// Parses every stored address. A failure becomes `err("invalid DC <id> <column> '<value>'
    /// <context>: <reason>")`, so callers pick the error variant and where the record came from.
    pub(crate) fn parse_addrs(
        &self,
        context: &str,
        err: fn(String) -> StorageError,
    ) -> Result<DcEndpointAddrs, StorageError> {
        let optional = |column, value: &Option<String>| {
            value
                .as_deref()
                .map(|addr| self.parse_addr(column, addr, context, err))
                .transpose()
        };
        Ok(DcEndpointAddrs {
            ipv4: self.parse_addr("ipv4", &self.ipv4, context, err)?,
            ipv6: self.parse_addr("ipv6", &self.ipv6, context, err)?,
            media_only: optional("media_only_addr", &self.media_only_addr)?,
            cdn: optional("cdn_addr", &self.cdn_addr)?,
        })
    }

    fn parse_addr<T: FromStr<Err = AddrParseError>>(
        &self,
        column: &str,
        value: &str,
        context: &str,
        err: fn(String) -> StorageError,
    ) -> Result<T, StorageError> {
        value.parse().map_err(|e| {
            err(format!(
                "invalid DC {} {column} '{value}'{context}: {e}",
                self.dc_id
            ))
        })
    }
}

/// Outcome summary returned by [`crate::StorageHandle::reconcile_on_startup`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub paused_interrupted: Vec<TransferId>,
    pub finalized_completed: Vec<TransferId>,
    pub failed_unsafe_paths: Vec<TransferId>,
    pub bitmaps_reset: Vec<TransferId>,
    pub preserved_for_resume: Vec<TransferId>,
}

/// Computes the CRC-32 checksum over up to the first 4096 bytes of `.part` header data.
pub fn compute_part_header_crc32(bytes: &[u8]) -> u32 {
    let prefix = &bytes[..bytes.len().min(4096)];
    crc32fast::hash(prefix)
}

pub(crate) fn transfer_kind_from_str(s: &str) -> Result<TransferKind, StorageError> {
    match s {
        "download" => Ok(TransferKind::Download),
        "upload" => Ok(TransferKind::Upload),
        "forward" => Ok(TransferKind::Forward),
        other => Err(StorageError::DatabaseCorrupted(format!(
            "unknown transfer kind '{other}'"
        ))),
    }
}

pub(crate) fn transfer_state_from_str(s: &str) -> Result<TransferState, StorageError> {
    match s {
        "queued" => Ok(TransferState::Queued),
        "resolving" => Ok(TransferState::Resolving),
        "running" => Ok(TransferState::Running),
        "paused" => Ok(TransferState::Paused),
        "waiting_rate_limit" => Ok(TransferState::WaitingRateLimit),
        "completed" => Ok(TransferState::Completed),
        "failed" => Ok(TransferState::Failed),
        "canceled" => Ok(TransferState::Canceled),
        other => Err(StorageError::DatabaseCorrupted(format!(
            "unknown transfer state '{other}'"
        ))),
    }
}

pub(crate) fn peer_kind_to_str(kind: PeerIdKind) -> &'static str {
    match kind {
        PeerIdKind::User => "user",
        PeerIdKind::Chat => "chat",
        PeerIdKind::Channel => "channel",
    }
}

pub(crate) fn peer_kind_from_str(s: &str) -> Result<PeerIdKind, StorageError> {
    match s {
        "user" => Ok(PeerIdKind::User),
        "chat" => Ok(PeerIdKind::Chat),
        "channel" => Ok(PeerIdKind::Channel),
        other => Err(StorageError::DatabaseCorrupted(format!(
            "unknown peer kind '{other}'"
        ))),
    }
}

/// Optimistic concurrency precondition checked inside [`crate::StorageHandle::claim_task_running`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskClaimPrecondition {
    /// Do not require a specific prior row snapshot (used on restart).
    #[default]
    Any,
    /// Require that no task row currently exists for `spec.task.id`.
    Absent,
    /// Require that an existing row still matches the state, attempt count, and `updated_at_ms`
    /// observed when preparing the claim.
    Matches {
        state: TransferState,
        attempt: u32,
        updated_at_ms: i64,
    },
}

impl TaskClaimPrecondition {
    /// Pins a resume to the task version observed during preparation, including its absence.
    pub fn for_resume(existing: Option<&TransferTask>) -> Self {
        match existing {
            None => Self::Absent,
            Some(task) => Self::Matches {
                state: task.state,
                attempt: task.attempt,
                updated_at_ms: task.updated_at_ms,
            },
        }
    }
}

/// Specification for atomically claiming a transfer task into [`TransferState::Running`].
#[derive(Debug, Clone)]
pub struct TaskClaimSpec {
    pub task: TransferTask,
    pub restart: bool,
    /// Optimistic precondition checked inside `BEGIN IMMEDIATE` when `!restart`.
    pub precondition: TaskClaimPrecondition,
    pub part_header_crc32: Option<u32>,
    /// Optional `app_metadata` `(key, value)` applied inside the same `BEGIN IMMEDIATE`
    /// transaction (`Some(val)` upserts, `None` deletes).
    pub metadata_update: Option<(String, Option<String>)>,
    pub now_ms: i64,
}

impl TaskClaimSpec {
    /// A checked download needs a fresh preflight, even without extension rewriting.
    pub const CHECKED_DOWNLOAD: &'static str = r#"{"requires_plan":true}"#;

    pub fn download_policy_key(id: TransferId) -> String {
        format!("download_rewrite:{id}")
    }
}

/// Outcome of an atomic [`crate::StorageHandle::claim_task_running`] attempt.
#[derive(Debug, Clone)]
pub enum TaskClaimOutcome {
    /// Task was atomically inserted/updated and transitioned into [`TransferState::Running`].
    Claimed {
        prev_state: TransferState,
        task: Box<TransferTask>,
    },
    /// An existing row belongs to a different kind or namespace.
    WrongOwner,
    /// An existing row is already in an active state (`Resolving`, `Running`, or `WaitingRateLimit`).
    AlreadyActive,
    /// An existing row is in a terminal state (`Completed` or `Canceled`) and `restart` was `false`.
    Terminal(TransferState),
    /// The persisted row changed between preparation and `BEGIN IMMEDIATE`; caller should re-read and retry.
    Stale,
}

/// Outcome of a conditional [`crate::StorageHandle::update_task_state_if`] transition.
#[derive(Debug, Clone)]
pub enum TaskStateUpdateOutcome {
    /// Task matched `expected_from` and transitioned atomically.
    Updated(Box<TransferTask>),
    /// Task was in a different persisted state inside the transaction; no mutation occurred.
    StateMismatch(TransferState),
}

pub(crate) fn u64_to_i64(val: u64, field: &str) -> Result<i64, StorageError> {
    i64::try_from(val)
        .map_err(|_| StorageError::Sqlite(format!("{field} value {val} exceeds i64::MAX")))
}

pub(crate) fn i64_to_u64(val: i64, field: &str) -> Result<u64, StorageError> {
    u64::try_from(val)
        .map_err(|_| StorageError::DatabaseCorrupted(format!("negative {field} value {val}")))
}
