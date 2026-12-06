use std::fmt;
use std::path::PathBuf;

use ratatui::layout::Rect;
use tdl_core::{Namespace, TransferId, TransferKind, TransferState, TransferTask};
use tdl_engine::{
    AccountSummary, AuthSessionInfo, DcPoolTelemetry, DoctorReport, EngineEvent, EngineSnapshot,
    LogoutSummary, QrStepOutcome, RateLimitKind, TaskProgressSnapshot, TdataImportOutcome,
    TdataInspection, TwoFactorChallenge,
};
use tdl_protocol::{
    CodeToken, DialogSummary, FileLocation, ForumTopicSummary, MessageSummary, PeerRefData,
};
use tdl_storage::{NamespaceRecord, TransferHistoryEntry};
use zeroize::Zeroizing;

use crate::config::TuiView;
use crate::text::sanitize_single_line;

/// Active pane focus inside split views (`Chats`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChatsPaneFocus {
    #[default]
    ChatsList,
    MediaList,
}

/// Interactive authentication modal state for the `Accounts` view.
#[derive(Clone)]
pub enum AuthModal {
    PhoneInput {
        phone: String,
    },
    CodeInput {
        token: CodeToken,
        code: Zeroizing<String>,
    },
    PasswordInput {
        challenge: TwoFactorChallenge,
        password: Zeroizing<String>,
    },
    QrLogin {
        login_url: String,
        expires_unix: i32,
        status: String,
    },
    ConfirmLogout {
        namespace: Namespace,
    },
    TdataImport {
        path: String,
        passcode: Zeroizing<String>,
        editing_passcode: bool,
        inspection: Option<TdataInspection>,
        selected_account: usize,
    },
}

impl AuthModal {
    /// The text field that typing and pasting edit, if the dialog has one. Secret fields stay
    /// in their `Zeroizing` wrapper; callers only borrow the text.
    pub(crate) fn field_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::PhoneInput { phone } => Some(phone),
            Self::CodeInput { code, .. } => Some(&mut **code),
            Self::PasswordInput { password, .. } => Some(&mut **password),
            Self::TdataImport {
                path,
                passcode,
                editing_passcode,
                ..
            } => Some(if *editing_passcode {
                &mut **passcode
            } else {
                path
            }),
            Self::QrLogin { .. } | Self::ConfirmLogout { .. } => None,
        }
    }
}

impl fmt::Debug for AuthModal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PhoneInput { phone } => {
                f.debug_struct("PhoneInput").field("phone", phone).finish()
            }
            Self::CodeInput { token, .. } => f
                .debug_struct("CodeInput")
                .field("token", token)
                .field("code", &"[REDACTED]")
                .finish(),
            Self::PasswordInput { challenge, .. } => f
                .debug_struct("PasswordInput")
                .field("challenge", challenge)
                .field("password", &"[REDACTED]")
                .finish(),
            Self::QrLogin {
                login_url,
                expires_unix,
                status,
            } => f
                .debug_struct("QrLogin")
                .field("login_url", login_url)
                .field("expires_unix", expires_unix)
                .field("status", status)
                .finish(),
            Self::ConfirmLogout { namespace } => f
                .debug_struct("ConfirmLogout")
                .field("namespace", namespace)
                .finish(),
            Self::TdataImport {
                path,
                editing_passcode,
                inspection,
                selected_account,
                ..
            } => f
                .debug_struct("TdataImport")
                .field("path", path)
                .field("passcode", &"[REDACTED]")
                .field("editing_passcode", editing_passcode)
                .field("inspection", inspection)
                .field("selected_account", selected_account)
                .finish(),
        }
    }
}

/// Cached dialog entry with lazy-loaded forum topics and message history.
#[derive(Debug, Clone)]
pub struct ChatEntry {
    pub dialog: DialogSummary,
    pub topics: Vec<ForumTopicSummary>,
    pub messages: Vec<MessageSummary>,
    pub loaded: bool,
    pub loading: bool,
    pub error: Option<String>,
}

impl ChatEntry {
    /// Returns messages in this dialog that carry media attachments.
    pub fn media_messages(&self) -> Vec<&MessageSummary> {
        self.messages.iter().filter(|m| m.media.is_some()).collect()
    }
}

/// Merged account/namespace entry displayed in the `Accounts` view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountEntry {
    pub namespace: Namespace,
    pub authenticated: bool,
    pub app_kind: String,
    pub home_dc: i32,
    pub user_id: Option<i64>,
    pub username: Option<String>,
}

impl AccountEntry {
    /// The row for an account nothing is stored for yet: signed out, on the built-in app.
    pub(crate) fn signed_out(namespace: Namespace) -> Self {
        Self {
            namespace,
            authenticated: false,
            app_kind: "builtin".to_string(),
            home_dc: 0,
            user_id: None,
            username: None,
        }
    }
}

/// Recorded rate-limit wait event for the `Network` diagnostics view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitRecord {
    pub dc_id: Option<i32>,
    pub peer_id: Option<i64>,
    pub wait_seconds: u32,
    pub premium: bool,
    pub kind: RateLimitKind,
}

/// Transient footer status message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusBanner {
    pub is_error: bool,
    pub message: String,
}

/// A newer stable release of tdln, as the worker found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOffer {
    /// The running version (`0.1.6`).
    pub current: String,
    /// The newer release (`0.1.7`).
    pub latest: String,
    pub release_url: String,
    /// How this copy was installed, e.g. `npm (global)`.
    pub installed_with: String,
    /// The command that updates this copy, when tdln leaves that to a package manager.
    /// `None` means tdln replaces its own binary.
    pub command: Option<String>,
}

/// How far the offered update has got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdatePhase {
    Offered,
    Installing,
    /// The new binary is in place; this session still runs the old one.
    Installed,
    Failed(String),
}

/// The update the TUI offers: the release, how far installing it got, and whether the
/// banner was put away for this session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateState {
    pub offer: UpdateOffer,
    pub phase: UpdatePhase,
    pub dismissed: bool,
}

impl UpdateState {
    /// Whether tdln can install this release itself, rather than pointing at a command.
    pub fn installs_itself(&self) -> bool {
        self.offer.command.is_none()
    }
}

/// Recorded widget hitboxes from the most recent [`crate::render`] pass for mouse handling.
#[derive(Debug, Clone, Default)]
pub struct RenderHitboxes {
    pub header_tabs: [Option<(Rect, TuiView)>; 6],
    pub primary_list_area: Option<Rect>,
    pub primary_list_offset: usize,
    pub secondary_list_area: Option<Rect>,
    pub secondary_list_offset: usize,
}

/// Commands emitted synchronously by [`crate::TuiApp`] for asynchronous execution by the worker.
#[derive(Clone)]
pub enum UiCommand {
    Quit,
    RefreshAll,
    RefreshTasks,
    PauseTask(TransferId),
    ResumeTask(TransferId),
    CancelTask(TransferId),
    LoadDialogs,
    LoadChatMedia {
        peer: PeerRefData,
        is_forum: bool,
    },
    StartMediaDownload {
        peer_title: String,
        message: Box<MessageSummary>,
    },
    RefreshNetworkMetrics,
    RefreshNetworkDiagnostics,
    SwitchNamespace(Namespace),
    LoginCodeStart {
        req_id: u64,
        phone: String,
    },
    LoginCodeComplete {
        req_id: u64,
        token: CodeToken,
        code: Zeroizing<String>,
    },
    LoginPassword {
        req_id: u64,
        challenge: TwoFactorChallenge,
        password: Zeroizing<Vec<u8>>,
    },
    LoginQrStart {
        req_id: u64,
    },
    LoginQrStep {
        req_id: u64,
        background: bool,
    },
    InspectTdata {
        req_id: u64,
        path: Option<PathBuf>,
        passcode: Zeroizing<Vec<u8>>,
    },
    ImportTdata {
        req_id: u64,
        path: Option<PathBuf>,
        passcode: Zeroizing<Vec<u8>>,
        account_index: Option<u32>,
    },
    Logout(Option<Namespace>),
    /// Replaces this binary with release `version`.
    InstallUpdate {
        version: String,
    },
    /// Stops offering release `version`.
    SkipUpdate {
        version: String,
    },
}

impl UiCommand {
    /// Returns the monotonic auth request token carried by interactive auth commands.
    pub(crate) const fn auth_req_id(&self) -> Option<u64> {
        match *self {
            Self::LoginCodeStart { req_id, .. }
            | Self::LoginCodeComplete { req_id, .. }
            | Self::LoginPassword { req_id, .. }
            | Self::LoginQrStart { req_id }
            | Self::LoginQrStep { req_id, .. }
            | Self::InspectTdata { req_id, .. }
            | Self::ImportTdata { req_id, .. } => Some(req_id),
            _ => None,
        }
    }
}

impl fmt::Debug for UiCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Quit => f.write_str("Quit"),
            Self::RefreshAll => f.write_str("RefreshAll"),
            Self::RefreshTasks => f.write_str("RefreshTasks"),
            Self::PauseTask(id) => f.debug_tuple("PauseTask").field(id).finish(),
            Self::ResumeTask(id) => f.debug_tuple("ResumeTask").field(id).finish(),
            Self::CancelTask(id) => f.debug_tuple("CancelTask").field(id).finish(),
            Self::LoadDialogs => f.write_str("LoadDialogs"),
            Self::LoadChatMedia { peer, is_forum } => f
                .debug_struct("LoadChatMedia")
                .field("peer", peer)
                .field("is_forum", is_forum)
                .finish(),
            Self::StartMediaDownload {
                peer_title,
                message,
            } => f
                .debug_struct("StartMediaDownload")
                .field("peer_title", peer_title)
                .field("message", message)
                .finish(),
            Self::RefreshNetworkMetrics => f.write_str("RefreshNetworkMetrics"),
            Self::RefreshNetworkDiagnostics => f.write_str("RefreshNetworkDiagnostics"),
            Self::SwitchNamespace(ns) => f.debug_tuple("SwitchNamespace").field(ns).finish(),
            Self::LoginCodeStart { req_id, phone } => f
                .debug_struct("LoginCodeStart")
                .field("req_id", req_id)
                .field("phone", phone)
                .finish(),
            Self::LoginCodeComplete { req_id, token, .. } => f
                .debug_struct("LoginCodeComplete")
                .field("req_id", req_id)
                .field("token", token)
                .field("code", &"[REDACTED]")
                .finish(),
            Self::LoginPassword {
                req_id, challenge, ..
            } => f
                .debug_struct("LoginPassword")
                .field("req_id", req_id)
                .field("challenge", challenge)
                .field("password", &"[REDACTED]")
                .finish(),
            Self::LoginQrStart { req_id } => f
                .debug_struct("LoginQrStart")
                .field("req_id", req_id)
                .finish(),
            Self::LoginQrStep { req_id, background } => f
                .debug_struct("LoginQrStep")
                .field("req_id", req_id)
                .field("background", background)
                .finish(),
            Self::InspectTdata { req_id, path, .. } => f
                .debug_struct("InspectTdata")
                .field("req_id", req_id)
                .field("path", path)
                .field("passcode", &"[REDACTED]")
                .finish(),
            Self::ImportTdata {
                req_id,
                path,
                account_index,
                ..
            } => f
                .debug_struct("ImportTdata")
                .field("req_id", req_id)
                .field("path", path)
                .field("passcode", &"[REDACTED]")
                .field("account_index", account_index)
                .finish(),
            Self::Logout(ns) => f.debug_tuple("Logout").field(ns).finish(),
            Self::InstallUpdate { version } => f
                .debug_struct("InstallUpdate")
                .field("version", version)
                .finish(),
            Self::SkipUpdate { version } => f
                .debug_struct("SkipUpdate")
                .field("version", version)
                .finish(),
        }
    }
}

/// Updates delivered asynchronously from the background worker to [`crate::TuiApp`].
#[derive(Debug, Clone)]
pub enum WorkerUpdate {
    EngineEvent(Box<EngineEvent>),
    EngineSnapshot(Box<EngineSnapshot>),
    TasksLoaded {
        namespace: Namespace,
        tasks: Vec<TransferTask>,
    },
    HistoryLoaded {
        namespace: Namespace,
        history: Vec<TransferHistoryEntry>,
    },
    DialogsLoaded {
        namespace: Namespace,
        dialogs: Vec<DialogSummary>,
        error: Option<String>,
    },
    ChatMediaLoaded {
        namespace: Namespace,
        peer: PeerRefData,
        topics: Vec<ForumTopicSummary>,
        messages: Vec<MessageSummary>,
        error: Option<String>,
    },
    NetworkMetricsLoaded {
        namespace: Namespace,
        pool: DcPoolTelemetry,
        ntp_offset_ms: Option<i64>,
    },
    NetworkDiagnosticsLoaded {
        namespace: Namespace,
        pool: DcPoolTelemetry,
        ntp_offset_ms: Option<i64>,
        doctor: Option<Box<DoctorReport>>,
        error: Option<String>,
    },
    AccountsLoaded {
        accounts: Vec<AccountSummary>,
        namespaces: Vec<NamespaceRecord>,
        error: Option<String>,
    },
    /// Building the engine for `requested` failed; the worker stays on `active_namespace`.
    NamespaceSwitchFailed {
        requested: Namespace,
        active_namespace: Namespace,
        message: String,
    },
    AuthFailed {
        namespace: Namespace,
        req_id: u64,
        message: String,
    },
    AuthCodeSent {
        namespace: Namespace,
        req_id: u64,
        token: CodeToken,
    },
    AuthPasswordRequired {
        namespace: Namespace,
        req_id: u64,
        challenge: TwoFactorChallenge,
    },
    AuthQrStep {
        namespace: Namespace,
        req_id: u64,
        step: QrStepOutcome,
    },
    AuthCompleted(AuthSessionInfo),
    TdataInspected {
        namespace: Namespace,
        req_id: u64,
        inspection: TdataInspection,
    },
    TdataImported(TdataImportOutcome),
    LoggedOut(LogoutSummary),
    StatusBanner {
        is_error: bool,
        message: String,
    },
    /// A newer stable release is out.
    UpdateAvailable(UpdateOffer),
    /// Release `version` replaced this binary.
    UpdateInstalled {
        version: String,
    },
    /// Installing release `version` failed.
    UpdateFailed {
        version: String,
        message: String,
    },
}

impl WorkerUpdate {
    /// The account the worker produced this update for, when it is tied to one. Only the
    /// worker on the active account tags updates with it, so a mismatch means the UI has
    /// switched away since; a match confirms a pending switch.
    pub(crate) fn namespace(&self) -> Option<&Namespace> {
        match self {
            Self::TasksLoaded { namespace, .. }
            | Self::HistoryLoaded { namespace, .. }
            | Self::DialogsLoaded { namespace, .. }
            | Self::ChatMediaLoaded { namespace, .. }
            | Self::NetworkMetricsLoaded { namespace, .. }
            | Self::NetworkDiagnosticsLoaded { namespace, .. }
            | Self::AuthFailed { namespace, .. }
            | Self::AuthCodeSent { namespace, .. }
            | Self::AuthPasswordRequired { namespace, .. }
            | Self::AuthQrStep { namespace, .. }
            | Self::TdataInspected { namespace, .. } => Some(namespace),
            Self::NamespaceSwitchFailed { requested, .. } => Some(requested),
            Self::EngineEvent(_)
            | Self::EngineSnapshot(_)
            | Self::AccountsLoaded { .. }
            | Self::AuthCompleted(_)
            | Self::TdataImported(_)
            | Self::LoggedOut(_)
            | Self::StatusBanner { .. }
            | Self::UpdateAvailable(_)
            | Self::UpdateInstalled { .. }
            | Self::UpdateFailed { .. } => None,
        }
    }
}

/// Derives a safe display name for a [`TransferTask`].
pub(crate) fn task_name(task: &TransferTask) -> String {
    if let Some(ref media) = task.media
        && let Some(ref name) = media.file_name
        && !name.trim().is_empty()
    {
        return sanitize_single_line(name);
    }
    if let Some(ref dest) = task.destination
        && let Some(name) = dest.file_name().and_then(|s| s.to_str())
        && !name.is_empty()
    {
        return sanitize_single_line(name);
    }
    if let Some(ref dest) = task.destination {
        return sanitize_single_line(&dest.display().to_string());
    }
    task_label(task.id)
}

/// Label for a task with nothing better to show: `task-` and the first eight characters of
/// its id.
pub(crate) fn task_label(id: TransferId) -> String {
    format!("task-{}", &id.to_string()[..8])
}

/// Progress for a task the engine has not reported on yet: queued, nothing moving.
pub(crate) fn queued_progress(
    task_id: TransferId,
    namespace: Namespace,
    kind: TransferKind,
    total_bytes: u64,
) -> TaskProgressSnapshot {
    TaskProgressSnapshot {
        task_id,
        namespace,
        kind,
        state: TransferState::Queued,
        bytes_done: 0,
        total_bytes,
        chunks_done: 0,
        total_chunks: 0,
        bytes_per_sec: 0,
        eta_seconds: None,
        active_workers: 0,
        target_workers: 0,
        updated_at_ms: 0,
    }
}

/// Progress read off a stored task, for a transfer this engine is not running.
pub(crate) fn stored_progress(task: &TransferTask) -> TaskProgressSnapshot {
    TaskProgressSnapshot {
        state: task.state,
        bytes_done: task.bitmap.completed_bytes(),
        updated_at_ms: task.updated_at_ms,
        ..queued_progress(
            task.id,
            task.namespace.clone(),
            task.kind,
            task.bitmap.total_size(),
        )
    }
}

/// Derives a display filename for a [`MessageSummary`] attachment.
pub(crate) fn message_media_name(msg: &MessageSummary) -> String {
    let Some(media) = &msg.media else {
        return format!("msg_{}", msg.id);
    };
    if let Some(name) = &media.file_name
        && !name.trim().is_empty()
    {
        return sanitize_single_line(name);
    }
    match &media.location {
        FileLocation::Photo { id, .. } => format!("photo_{id}.jpg"),
        FileLocation::Document { id, .. } => {
            let ext = match media.mime_type.as_deref() {
                Some("video/mp4") => ".mp4",
                Some("image/jpeg") => ".jpg",
                Some("image/png") => ".png",
                Some("audio/mpeg") => ".mp3",
                Some("application/pdf") => ".pdf",
                _ => ".bin",
            };
            format!("{id}{ext}")
        }
        FileLocation::PeerPhoto { photo_id, .. } => format!("peer_photo_{photo_id}.jpg"),
    }
}
