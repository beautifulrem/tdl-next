use std::fmt;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;

use ratatui::layout::Rect;
use tdl_core::{Namespace, TransferId, TransferTask};
use tdl_engine::{
    AccountSummary, AuthSessionInfo, DcPoolTelemetry, DoctorReport, EngineEvent, EngineSnapshot,
    LogoutSummary, QrStepOutcome, RateLimitKind, TaskProgressSnapshot, TdataImportOutcome,
    TdataInspection, TwoFactorChallenge,
};
use tdl_protocol::{CodeToken, DialogSummary, ForumTopicSummary, MessageSummary, PeerRefData};
use tdl_storage::{NamespaceRecord, SessionRevision, TransferHistoryEntry};
use zeroize::{Zeroize, Zeroizing};

use crate::config::TuiView;
use crate::text::sanitize_single_line;

/// Active pane focus inside split views (`Chats`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChatsPaneFocus {
    #[default]
    ChatsList,
    MediaList,
}

/// Zeroized secret wrapper whose [`fmt::Debug`] output is always `"[REDACTED]"`.
#[derive(Clone, Default)]
pub struct Redacted<T: Zeroize>(Zeroizing<T>);

impl<T: Zeroize> Redacted<T> {
    /// Wraps a secret value so it is zeroized on drop and redacted in debug output.
    pub fn new(value: T) -> Self {
        Self(Zeroizing::new(value))
    }

    /// Unwraps the inner [`Zeroizing`] container without cloning.
    pub fn into_inner(self) -> Zeroizing<T> {
        self.0
    }
}

impl<T: Zeroize> From<Zeroizing<T>> for Redacted<T> {
    fn from(value: Zeroizing<T>) -> Self {
        Self(value)
    }
}

impl<T: Zeroize> fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl<T: Zeroize> Deref for Redacted<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Zeroize> DerefMut for Redacted<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T: Zeroize> Zeroize for Redacted<T> {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

/// Which sign-in flow should open once a prerequisite namespace switch or logout finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInIntent {
    PhoneInput,
    QrLogin,
    TdataImport,
}

impl SignInIntent {
    /// Builds the initial interactive modal for this sign-in flow.
    pub(crate) fn into_modal(self) -> AuthModal {
        match self {
            Self::PhoneInput => AuthModal::PhoneInput {
                phone: String::new(),
            },
            Self::QrLogin => AuthModal::QrLogin {
                login_url: Redacted::new(String::new()),
                expires_unix: 0,
                status: "Starting QR login…".to_string(),
            },
            Self::TdataImport => AuthModal::TdataImport {
                path: String::new(),
                passcode: Redacted::new(String::with_capacity(64)),
                editing_passcode: false,
                inspection: None,
                selected_account: 0,
            },
        }
    }
}

/// Which worker completion event unlocks a deferred sign-in modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingSignInWait {
    SessionOpened,
    AccountsLoaded,
    ProfileCleared(u64),
}

/// Deferred sign-in intent waiting for a namespace switch or logout to finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingSignIn {
    pub(crate) namespace: Namespace,
    pub(crate) intent: SignInIntent,
    pub(crate) wait_for: PendingSignInWait,
}

/// Interactive authentication modal state for the `Accounts` view.
#[derive(Debug, Clone)]
pub enum AuthModal {
    NewNamespace {
        name: String,
        intent: SignInIntent,
    },
    PhoneInput {
        phone: String,
    },
    CodeInput {
        token: CodeToken,
        code: Redacted<String>,
    },
    PasswordInput {
        challenge: TwoFactorChallenge,
        password: Redacted<String>,
    },
    QrLogin {
        login_url: Redacted<String>,
        expires_unix: i32,
        status: String,
    },
    ConfirmLogout {
        namespace: Namespace,
        revision: Option<SessionRevision>,
        next_sign_in: Option<SignInIntent>,
    },
    TdataImport {
        path: String,
        passcode: Redacted<String>,
        editing_passcode: bool,
        inspection: Option<TdataInspection>,
        selected_account: usize,
    },
}

impl AuthModal {
    /// The text field that typing and pasting edit, if the dialog has one. Secret fields stay
    /// in their [`Redacted`] wrapper; callers only borrow the text.
    pub(crate) fn field_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::NewNamespace { name, .. } => Some(name),
            Self::PhoneInput { phone } => Some(phone),
            Self::CodeInput { code, .. } => Some(code),
            Self::PasswordInput { password, .. } => Some(password),
            Self::TdataImport {
                path,
                passcode,
                editing_passcode,
                ..
            } => Some(if *editing_passcode { passcode } else { path }),
            Self::QrLogin { .. } | Self::ConfirmLogout { .. } => None,
        }
    }

    /// Clears cached tdata inspection state after path/passcode edits or an auth error.
    pub(crate) fn invalidate_tdata_inspection(&mut self) {
        if let Self::TdataImport {
            inspection,
            selected_account,
            ..
        } = self
        {
            *inspection = None;
            *selected_account = 0;
        }
    }
}

/// Cached dialog entry with lazy-loaded forum topics and message history.
#[derive(Debug, Clone)]
pub struct ChatEntry {
    pub dialog: DialogSummary,
    pub topics: Vec<ForumTopicSummary>,
    pub messages: Vec<MessageSummary>,
    /// Number of history entries inspected, including messages without media.
    pub scanned: usize,
    /// Exclusive history cursor. None after the last page.
    pub next_before: Option<i32>,
    pub loaded: bool,
    /// Cursor of the in-flight request. Zero refreshes the first page.
    pub loading_before: Option<i32>,
    pub error: Option<String>,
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
    pub header_tabs: [Option<(Rect, TuiView)>; TuiView::ALL.len()],
    pub primary_list_area: Option<Rect>,
    pub primary_list_offset: usize,
    pub secondary_list_area: Option<Rect>,
    pub secondary_list_offset: usize,
}

/// Commands emitted synchronously by [`crate::TuiApp`] for asynchronous execution by the worker.
#[derive(Debug, Clone)]
pub enum UiCommand {
    Quit,
    RefreshAll,
    RefreshTasks,
    PauseTask(TransferId),
    ResumeTask(TransferId),
    CancelTask(TransferId),
    LoadDialogs,
    LoadChatMedia {
        before: i32,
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
    /// Open a namespace for sign-in only when the current transfers can be left alone.
    OpenForSignIn(Namespace),
    LoginCodeStart {
        req_id: u64,
        phone: String,
    },
    LoginCodeComplete {
        req_id: u64,
        token: CodeToken,
        code: Redacted<String>,
    },
    LoginPassword {
        req_id: u64,
        challenge: TwoFactorChallenge,
        password: Redacted<Vec<u8>>,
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
        passcode: Redacted<Vec<u8>>,
    },
    ImportTdata {
        req_id: u64,
        path: Option<PathBuf>,
        passcode: Redacted<String>,
        account_index: Option<u32>,
        inspection: Option<TdataInspection>,
    },
    Logout(Option<Namespace>),
    LogoutSession {
        namespace: Namespace,
        revision: SessionRevision,
    },
    /// Local cleanup only. Never revoke a Telegram session during recovery.
    ClearProfile {
        req_id: u64,
        namespace: Namespace,
        revision: SessionRevision,
    },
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

/// Updates delivered asynchronously from the background worker to [`crate::TuiApp`].
#[derive(Debug, Clone)]
pub enum WorkerUpdate {
    /// A different process replaced or removed the active session.
    SessionChanged {
        namespace: Namespace,
    },
    /// Local cleanup and creation of a fresh, signed-out backend both succeeded.
    ProfileCleared {
        namespace: Namespace,
        req_id: u64,
    },
    /// The current backend cannot be used until the namespace is reopened.
    SessionReopenRequired {
        namespace: Namespace,
        message: String,
    },
    /// A requested switch or reopen has installed its new backend.
    SessionOpened {
        namespace: Namespace,
    },
    EngineEvent(Box<EngineEvent>),
    EngineSnapshot(Box<EngineSnapshot>),
    /// First full snapshot after the worker skips a gap in the event stream.
    ProgressResync {
        namespace: Namespace,
        snapshot: Box<EngineSnapshot>,
    },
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
        before: i32,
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
        revisions: std::collections::HashMap<Namespace, SessionRevision>,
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
    AuthCompleted {
        req_id: u64,
        info: AuthSessionInfo,
    },
    TdataInspected {
        namespace: Namespace,
        req_id: u64,
        inspection: TdataInspection,
    },
    TdataImported {
        req_id: u64,
        outcome: TdataImportOutcome,
    },
    LoggedOut(LogoutSummary),
    LogoutFailed {
        namespace: Namespace,
        message: String,
    },
    StatusBanner {
        namespace: Namespace,
        is_error: bool,
        message: String,
    },
    /// A newer stable release is out.
    UpdateAvailable(UpdateOffer),
    /// Outcome of saving a skipped release, independent of the active account.
    UpdateSkipFinished {
        version: String,
        result: Result<(), &'static str>,
    },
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
            Self::SessionChanged { namespace }
            | Self::SessionOpened { namespace }
            | Self::ProgressResync { namespace, .. }
            | Self::TasksLoaded { namespace, .. }
            | Self::HistoryLoaded { namespace, .. }
            | Self::DialogsLoaded { namespace, .. }
            | Self::ChatMediaLoaded { namespace, .. }
            | Self::NetworkMetricsLoaded { namespace, .. }
            | Self::NetworkDiagnosticsLoaded { namespace, .. }
            | Self::AuthFailed { namespace, .. }
            | Self::AuthCodeSent { namespace, .. }
            | Self::AuthPasswordRequired { namespace, .. }
            | Self::AuthQrStep { namespace, .. }
            | Self::TdataInspected { namespace, .. }
            | Self::ProfileCleared { namespace, .. }
            | Self::SessionReopenRequired { namespace, .. }
            | Self::LogoutFailed { namespace, .. }
            | Self::StatusBanner { namespace, .. } => Some(namespace),
            Self::NamespaceSwitchFailed { requested, .. } => Some(requested),
            Self::AuthCompleted { info, .. } => Some(&info.namespace),
            Self::TdataImported { outcome, .. } => Some(&outcome.session.namespace),
            Self::EngineEvent(_)
            | Self::EngineSnapshot(_)
            | Self::AccountsLoaded { .. }
            | Self::LoggedOut(_)
            | Self::UpdateAvailable(_)
            | Self::UpdateSkipFinished { .. }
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

/// Progress read off a stored task, for a transfer this engine is not running.
pub(crate) fn stored_progress(task: &TransferTask) -> TaskProgressSnapshot {
    TaskProgressSnapshot {
        state: task.state,
        bytes_done: task.bitmap.completed_bytes(),
        ..TaskProgressSnapshot::queued(
            task.id,
            task.namespace.clone(),
            task.kind,
            task.bitmap.total_size(),
            task.updated_at_ms,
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
    tdl_engine::fallback_media_name(media, ".bin")
}
