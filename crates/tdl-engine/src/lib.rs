#![forbid(unsafe_code)]

//! Headless adaptive transfer engine kernel, DC lane coordinator, bounded disk I/O,
//! and application services for TDL Next.
//!
//! Contains zero UI (`clap`, `ratatui`, `crossterm`), HTTP server (`axum`, `hyper`),
//! or `grammers-*` dependencies.

mod adaptive;
mod config;
mod diagnostic;
mod disk;
mod engine;
mod error;
mod events;
mod mp4;
mod pool;
mod rate_limit;
mod scheduler;
mod serve_stream;
mod services;
mod takeout;
mod transfer_lock;

pub use adaptive::AdaptiveConcurrencyController;
pub use config::{AdaptiveConfig, DiskIoConfig, EngineConfig};
pub use diagnostic::ErrorDiagnostic;
pub use disk::{BoundedDiskWriter, resolve_download_paths};
pub use engine::{EngineHandle, OpenNamespaceOptions};
pub use error::EngineError;
pub use events::{
    DcCooldownInfo, DcPoolTelemetry, EngineEvent, EngineEventBus, EngineSnapshot, NoticeLevel,
    RateLimitKind, TaskProgressSnapshot, TransferUpdateKind, is_stale_transfer_update,
};
pub use pool::DcPoolCoordinator;
pub use scheduler::{
    KernelDownloadRequest, KernelDownloadResult, KernelUploadRequest, UploadedFileHandle,
    plan_gap_chunks,
};
pub use serve_stream::{ServeAllowlist, ServeMediaEntry, ServeMediaRangeReader};
pub use services::account::{
    AccountSummary, LogoutSummary, format_accounts_json, format_accounts_jsonl,
    format_accounts_table, list_local_accounts,
};
pub use services::auth::{
    AuthSessionInfo, LoginStepOutcome, QrStepOutcome, TdataAccountSelector, TdataAccountSummary,
    TdataImportOptions, TdataImportOutcome, TdataInspection, TwoFactorChallenge, inspect_tdata,
};
pub use services::backup::{
    BackupOptions, BackupSummary, RecoverOptions, recover_backup, recover_backup_in_data_dir,
};
pub use services::chat::{
    ChatDialogRecord, ChatExportOptions, ChatExportSummary, ChatExportType, ChatTopicRecord,
    ChatUsersOptions, ChatUsersSummary, format_chats_json, format_chats_jsonl, format_chats_table,
};
pub use services::dl::{
    DownloadOptions, DownloadPreviewItem, DownloadSummary, DownloadedItem, ServeSession,
};
pub use services::doctor::{
    ConnectivityDiagnostics, DoctorReport, NtpDiagnostics, RedactedConfigReport,
    RedactedProxyReport, SecretDiagnostics, StorageDiagnostics, doctor_preflight_diagnostics,
    format_doctor_table,
};
pub use services::forward::{
    ForwardDryRunItem, ForwardMode, ForwardOptions, ForwardSummary, ForwardedItem,
};
pub use services::mime::{ext_for_mime, fallback_media_name};
pub use services::plan::TransferPlan;
pub use services::up::{UploadOptions, UploadPreviewItem, UploadSummary, UploadedItemResult};
pub use services::update::{
    InstallChannel, NOTICE_STATE_FILE, NodeManager, NodeScope, NoticeState, UpdateApplyResult,
    UpdateCheckResult, UpdateNotice, UpdateNotifier, UpdateOptions, UpdatePublicKey, UpdateRoute,
    apply_update, check_update, detect_install_channel, extract_binary_from_zip,
    fetch_latest_stable, update_check_disabled_by_env,
};
pub use takeout::{TakeoutLease, TakeoutManager};
/// Cooperative, cloneable cancellation token with downward propagation to child tokens.
pub use tokio_util::sync::CancellationToken as CancelToken;
