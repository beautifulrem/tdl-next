#![forbid(unsafe_code)]

//! Headless adaptive transfer engine kernel, DC lane coordinator, bounded disk I/O,
//! and application services for TDL Next.
//!
//! Contains zero UI (`clap`, `ratatui`, `crossterm`), HTTP server (`axum`, `hyper`),
//! or `grammers-*` dependencies.

mod adaptive;
mod cancel;
mod config;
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
pub(crate) mod transfer_lock;

pub use adaptive::AdaptiveConcurrencyController;
pub use cancel::CancelToken;
pub use config::{AdaptiveConfig, DiskIoConfig, EngineConfig, TestHarnessConfig};
pub use disk::{BoundedDiskWriter, StagingPaths, resolve_download_paths};
pub use engine::EngineHandle;
pub use error::EngineError;
pub use events::{
    DcCooldownInfo, DcPoolTelemetry, EngineEvent, EngineEventBus, EngineSnapshot, NoticeLevel,
    RateLimitKind, TaskProgressSnapshot,
};
pub use pool::{DcPoolCoordinator, TaskSlotPermit};
pub use scheduler::{
    KernelDownloadRequest, KernelDownloadResult, KernelUploadRequest, TransferKernel,
    UploadedFileHandle, plan_gap_chunks,
};
pub use serve_stream::{ServeAllowlist, ServeMediaEntry, ServeMediaRangeReader};
pub use services::account::{
    AccountSummary, LogoutSummary, format_accounts_json, format_accounts_jsonl,
    format_accounts_table,
};
pub use services::auth::{
    AuthSessionInfo, LoginStepOutcome, QrStepOutcome, TdataAccountSelector, TdataAccountSummary,
    TdataImportOptions, TdataImportOutcome, TdataInspection, TwoFactorChallenge, inspect_tdata,
};
pub use services::backup::{BackupOptions, BackupSummary, RecoverOptions};
pub use services::chat::{
    ChatDialogRecord, ChatExportOptions, ChatExportSummary, ChatExportType, ChatTopicRecord,
    ChatUsersOptions, ChatUsersSummary, format_chats_json, format_chats_jsonl, format_chats_table,
};
pub use services::dl::{DownloadOptions, DownloadSummary, ServeSession};
pub use services::doctor::{
    ConnectivityDiagnostics, DoctorReport, NtpDiagnostics, RedactedConfigReport,
    RedactedProxyReport, SecretDiagnostics, StorageDiagnostics, format_doctor_json,
    format_doctor_table,
};
pub use services::forward::{ForwardDryRunItem, ForwardMode, ForwardOptions, ForwardSummary};
pub use services::up::{UploadOptions, UploadSummary, UploadedItemResult};
pub use services::update::{
    UpdateApplyResult, UpdateCheckResult, UpdateOptions, UpdatePublicKey, extract_binary_from_zip,
};
pub use takeout::{TakeoutLease, TakeoutManager};
pub use tdl_storage::RecoverReport;
