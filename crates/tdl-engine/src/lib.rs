#![forbid(unsafe_code)]

//! Headless adaptive transfer engine kernel, DC lane coordinator, bounded disk I/O,
//! and application services for TDL Next.
//!
//! Contains zero UI (`clap`, `ratatui`, `crossterm`), HTTP server (`axum`, `hyper`),
//! or `grammers-*` dependencies.

pub mod adaptive;
pub mod cancel;
pub mod config;
pub mod disk;
pub mod engine;
pub mod error;
pub mod events;
pub mod mp4;
pub mod pool;
pub mod rate_limit;
pub mod scheduler;
pub mod serve_stream;
pub mod services;
pub mod takeout;
pub(crate) mod transfer_lock;

pub use adaptive::AdaptiveConcurrencyController;
pub use cancel::CancelToken;
pub use config::{AdaptiveConfig, DiskIoConfig, EngineConfig, TestHarnessConfig};
pub use disk::{BoundedDiskReader, BoundedDiskWriter, StagingPaths, resolve_download_paths};
pub use engine::EngineHandle;
pub use error::EngineError;
pub use events::{
    DcCooldownInfo, DcPoolTelemetry, EngineEvent, EngineEventBus, EngineSnapshot, NoticeLevel,
    RateLimitKind, TaskProgressSnapshot,
};
pub use mp4::{Mp4Info, parse_mp4_info, parse_mp4_info_path};
pub use pool::{DcPoolCoordinator, TaskSlotPermit};
pub use rate_limit::CooldownRegistry;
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
    UpdateApplyResult, UpdateCheckResult, UpdateOptions, UpdatePublicKey, VersionCompare,
    asset_name_for, compare_update_versions, extract_binary_from_targz, extract_binary_from_zip,
    parse_checksums_txt,
};
pub use takeout::{TakeoutLease, TakeoutManager};
pub use tdl_storage::RecoverReport;
