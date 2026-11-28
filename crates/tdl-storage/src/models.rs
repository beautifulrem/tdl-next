use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tdl_core::{AppConfig, Namespace, TransferId, TransferKind, TransferState};
use tdl_protocol::PeerIdKind;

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
    /// Creates default storage options pointing to `<data_dir>/tdl.sqlite`.
    pub fn in_data_dir(data_dir: &std::path::Path) -> Self {
        Self {
            db_path: data_dir.join("tdl.sqlite"),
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
    pub total_bitmap_batches: u64,
    pub wal_checkpoint_count: u64,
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

/// Non-secret DC endpoint entry persisted in SQLite (`auth_key` is NEVER stored here).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DcEndpointRecord {
    pub dc_id: i32,
    pub ipv4: String,
    pub ipv6: String,
    pub media_only_addr: Option<String>,
    pub cdn_addr: Option<String>,
}

/// Redacted configuration audit entry stored in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigAuditEntry {
    pub id: i64,
    pub namespace: Namespace,
    pub changed_at_ms: i64,
    pub summary_json: String,
}

/// Redacted configuration summary serialized into `config_audit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RedactedConfigSummary {
    pub namespace: String,
    pub storage_kind: String,
    pub proxy_kind: String,
    pub tls_verify: bool,
    pub threads: usize,
    pub limit: usize,
    pub pool_size: usize,
    pub part_size: i32,
    pub app_kind: &'static str,
    pub api_id: i32,
    pub debug: bool,
    pub disable_progress_ps: bool,
}

impl RedactedConfigSummary {
    pub(crate) fn from_app_config(cfg: &AppConfig) -> Self {
        let (proxy_kind, tls_verify) = match &cfg.proxy {
            tdl_core::ProxyConfig::Direct => ("direct".to_string(), true),
            tdl_core::ProxyConfig::Socks5 { .. } => ("socks5".to_string(), true),
            tdl_core::ProxyConfig::HttpConnect {
                tls, tls_verify, ..
            } => (
                if *tls {
                    "https_connect".to_string()
                } else {
                    "http_connect".to_string()
                },
                *tls_verify,
            ),
        };
        let app_kind = match &cfg.app_profile {
            tdl_core::AppProfile::Builtin { .. } => "builtin",
            tdl_core::AppProfile::Desktop { .. } => "desktop",
            tdl_core::AppProfile::Custom { .. } => "custom",
        };
        let storage_kind = match cfg.storage.kind {
            tdl_core::StorageKind::Sqlite => "sqlite",
            tdl_core::StorageKind::Bolt => "bolt",
            tdl_core::StorageKind::File => "file",
        };
        Self {
            namespace: cfg.namespace.to_string(),
            storage_kind: storage_kind.to_string(),
            proxy_kind,
            tls_verify,
            threads: cfg.threads,
            limit: cfg.limit,
            pool_size: cfg.pool_size,
            part_size: cfg.part_size,
            app_kind,
            api_id: cfg.app_profile.api_id(),
            debug: cfg.debug,
            disable_progress_ps: cfg.disable_progress_ps,
        }
    }
}

/// Outcome summary returned by [`crate::StorageHandle::reconcile_on_startup`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub inspected_tasks: usize,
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

pub(crate) fn transfer_kind_to_str(kind: TransferKind) -> &'static str {
    match kind {
        TransferKind::Download => "download",
        TransferKind::Upload => "upload",
        TransferKind::Forward => "forward",
    }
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

pub(crate) fn transfer_state_to_str(state: TransferState) -> &'static str {
    match state {
        TransferState::Queued => "queued",
        TransferState::Resolving => "resolving",
        TransferState::Running => "running",
        TransferState::Paused => "paused",
        TransferState::WaitingRateLimit => "waiting_rate_limit",
        TransferState::Completed => "completed",
        TransferState::Failed => "failed",
        TransferState::Canceled => "canceled",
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

pub(crate) fn u64_to_i64(val: u64, field: &str) -> Result<i64, StorageError> {
    i64::try_from(val)
        .map_err(|_| StorageError::Sqlite(format!("{field} value {val} exceeds i64::MAX")))
}

pub(crate) fn i64_to_u64(val: i64, field: &str) -> Result<u64, StorageError> {
    u64::try_from(val)
        .map_err(|_| StorageError::DatabaseCorrupted(format!("negative {field} value {val}")))
}
