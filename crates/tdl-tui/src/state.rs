use std::collections::{BTreeMap, HashMap, VecDeque};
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

use crate::config::{TuiConfig, TuiView};
use crate::text::sanitize_single_line;
use crate::theme::TuiTheme;

/// Maximum number of throughput samples retained for the Network sparkline.
const MAX_THROUGHPUT_SAMPLES: usize = 60;
/// Maximum number of rate-limit events retained in diagnostics history.
const MAX_RATE_LIMIT_EVENTS: usize = 50;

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
    TdataImport {
        path: String,
        passcode: Zeroizing<String>,
        editing_passcode: bool,
        inspection: Option<TdataInspection>,
        selected_account: usize,
    },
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

/// Recorded rate-limit wait event for the `Network` diagnostics view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitRecord {
    pub task_id: Option<TransferId>,
    pub dc_id: Option<i32>,
    pub peer_id: Option<i64>,
    pub wait_seconds: u32,
    pub premium: bool,
    pub kind: RateLimitKind,
    pub until_ms: i64,
}

/// Transient footer status message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusBanner {
    pub is_error: bool,
    pub message: String,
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

/// Commands emitted synchronously by [`TuiApp`] for asynchronous execution by the worker.
#[derive(Clone)]
pub enum UiCommand {
    Quit,
    RefreshAll,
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
        phone: String,
    },
    LoginCodeComplete {
        token: CodeToken,
        code: Zeroizing<String>,
    },
    LoginPassword {
        challenge: TwoFactorChallenge,
        password: Zeroizing<Vec<u8>>,
    },
    LoginQrStart,
    LoginQrStep,
    InspectTdata {
        path: Option<PathBuf>,
        passcode: Zeroizing<Vec<u8>>,
    },
    ImportTdata {
        path: Option<PathBuf>,
        passcode: Zeroizing<Vec<u8>>,
        account_index: Option<u32>,
    },
    Logout(Option<Namespace>),
}

impl fmt::Debug for UiCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Quit => f.write_str("Quit"),
            Self::RefreshAll => f.write_str("RefreshAll"),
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
            Self::LoginCodeStart { phone } => f
                .debug_struct("LoginCodeStart")
                .field("phone", phone)
                .finish(),
            Self::LoginCodeComplete { token, .. } => f
                .debug_struct("LoginCodeComplete")
                .field("token", token)
                .field("code", &"[REDACTED]")
                .finish(),
            Self::LoginPassword { challenge, .. } => f
                .debug_struct("LoginPassword")
                .field("challenge", challenge)
                .field("password", &"[REDACTED]")
                .finish(),
            Self::LoginQrStart => f.write_str("LoginQrStart"),
            Self::LoginQrStep => f.write_str("LoginQrStep"),
            Self::InspectTdata { path, .. } => f
                .debug_struct("InspectTdata")
                .field("path", path)
                .field("passcode", &"[REDACTED]")
                .finish(),
            Self::ImportTdata {
                path,
                account_index,
                ..
            } => f
                .debug_struct("ImportTdata")
                .field("path", path)
                .field("passcode", &"[REDACTED]")
                .field("account_index", account_index)
                .finish(),
            Self::Logout(ns) => f.debug_tuple("Logout").field(ns).finish(),
        }
    }
}

/// Updates delivered asynchronously from the background worker to [`TuiApp`].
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
        dialogs: Vec<DialogSummary>,
        error: Option<String>,
    },
    ChatMediaLoaded {
        peer_id: i64,
        topics: Vec<ForumTopicSummary>,
        messages: Vec<MessageSummary>,
        error: Option<String>,
    },
    NetworkMetricsLoaded {
        pool: DcPoolTelemetry,
        ntp_offset_ms: Option<i64>,
    },
    NetworkDiagnosticsLoaded {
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
    AuthCodeSent(CodeToken),
    AuthPasswordRequired(TwoFactorChallenge),
    AuthQrStep(QrStepOutcome),
    AuthCompleted(AuthSessionInfo),
    TdataInspected(TdataInspection),
    TdataImported(TdataImportOutcome),
    LoggedOut(LogoutSummary),
    StatusBanner {
        is_error: bool,
        message: String,
    },
}

/// Synchronous state machine and view-model for the fullscreen TUI.
#[derive(Debug)]
pub struct TuiApp {
    pub config: TuiConfig,
    pub theme: TuiTheme,
    pub active_view: TuiView,
    pub active_namespace: Namespace,
    pub terminal_size: (u16, u16),

    // Overlay & filter state
    pub show_help: bool,
    pub filter_active: bool,
    pub filter_query: String,
    pub auth_modal: Option<AuthModal>,
    pub status: Option<StatusBanner>,
    pub show_transfer_detail: bool,

    // View 1 & 2: Transfers & Queue
    pub live_snapshots: HashMap<TransferId, TaskProgressSnapshot>,
    pub persisted_tasks: HashMap<TransferId, TransferTask>,
    pub transfers_selected: usize,
    pub queue_selected: usize,

    // View 3: History
    pub history: Vec<TransferHistoryEntry>,
    pub history_selected: usize,

    // View 4: Chats / Media Browser
    pub dialogs: Vec<ChatEntry>,
    pub dialogs_loading: bool,
    pub dialogs_error: Option<String>,
    pub chats_selected: usize,
    pub media_selected: usize,
    pub chats_focus: ChatsPaneFocus,

    // View 5: Network / Diagnostics
    pub pool_telemetry: DcPoolTelemetry,
    pub ntp_offset_ms: Option<i64>,
    pub doctor_report: Option<DoctorReport>,
    pub network_error: Option<String>,
    pub throughput_history: VecDeque<u64>,
    pub rate_limits: VecDeque<RateLimitRecord>,
    pub network_selected: usize,

    // View 6: Accounts / Settings
    pub accounts: Vec<AccountEntry>,
    pub accounts_error: Option<String>,
    pub accounts_selected: usize,

    // Hitboxes recorded by `render()`
    pub hitboxes: RenderHitboxes,
}

impl TuiApp {
    /// Initializes a new [`TuiApp`] from `config` and resolved `theme`.
    pub fn new(config: TuiConfig, theme: TuiTheme) -> Self {
        let active_view = config.initial_view;
        let active_namespace = config.namespace.clone();
        let initial_account = AccountEntry {
            namespace: active_namespace.clone(),
            authenticated: false,
            app_kind: "builtin".to_string(),
            home_dc: 0,
            user_id: None,
            username: None,
        };
        Self {
            config,
            theme,
            active_view,
            active_namespace,
            terminal_size: (80, 24),
            show_help: false,
            filter_active: false,
            filter_query: String::new(),
            auth_modal: None,
            status: None,
            show_transfer_detail: false,
            live_snapshots: HashMap::new(),
            persisted_tasks: HashMap::new(),
            transfers_selected: 0,
            queue_selected: 0,
            history: Vec::new(),
            history_selected: 0,
            dialogs: Vec::new(),
            dialogs_loading: false,
            dialogs_error: None,
            chats_selected: 0,
            media_selected: 0,
            chats_focus: ChatsPaneFocus::ChatsList,
            pool_telemetry: DcPoolTelemetry::default(),
            ntp_offset_ms: None,
            doctor_report: None,
            network_error: None,
            throughput_history: VecDeque::from([0]),
            rate_limits: VecDeque::new(),
            network_selected: 0,
            accounts: vec![initial_account],
            accounts_error: None,
            accounts_selected: 0,
            hitboxes: RenderHitboxes::default(),
        }
    }

    /// Returns the currently selected top-level view.
    pub const fn active_view(&self) -> TuiView {
        self.active_view
    }

    /// Records terminal resize dimensions.
    pub fn on_resize(&mut self, cols: u16, rows: u16) {
        self.terminal_size = (cols, rows);
    }

    /// Switches to `view` and clamps selection indices.
    pub fn set_view(&mut self, view: TuiView) -> Option<UiCommand> {
        self.active_view = view;
        self.clamp_selections();
        match view {
            TuiView::Chats if self.dialogs.is_empty() && !self.dialogs_loading => {
                self.dialogs_loading = true;
                Some(UiCommand::LoadDialogs)
            }
            TuiView::Network => Some(UiCommand::RefreshNetworkDiagnostics),
            TuiView::Accounts => Some(UiCommand::RefreshAll),
            _ => None,
        }
    }

    /// Switches the active account namespace, purging cached per-account UI state
    /// (`dialogs`, `messages`, `history`, `persisted_tasks`, modals) so private data
    /// from the previous namespace never leaks across accounts.
    pub fn switch_namespace(&mut self, ns: Namespace) -> UiCommand {
        self.active_namespace = ns.clone();
        self.live_snapshots.retain(|_, s| s.namespace == ns);
        self.persisted_tasks.clear();
        self.history.clear();
        self.dialogs.clear();
        self.dialogs_loading = true;
        self.dialogs_error = None;
        self.chats_focus = ChatsPaneFocus::ChatsList;
        self.auth_modal = None;
        self.doctor_report = None;
        self.network_error = None;
        self.transfers_selected = 0;
        self.queue_selected = 0;
        self.history_selected = 0;
        self.chats_selected = 0;
        self.media_selected = 0;
        self.status = Some(StatusBanner {
            is_error: false,
            message: format!("Switched active namespace to '{ns}'"),
        });
        self.clamp_selections();
        UiCommand::SwitchNamespace(ns)
    }

    /// Periodic tick hook: samples aggregate throughput for the Network sparkline.
    pub fn on_tick(&mut self) {
        let total_bps: u64 = self
            .live_snapshots
            .values()
            .filter(|s| s.state.is_active())
            .map(|s| s.bytes_per_sec)
            .fold(0u64, u64::saturating_add);
        if self.throughput_history.len() >= MAX_THROUGHPUT_SAMPLES {
            self.throughput_history.pop_front();
        }
        self.throughput_history.push_back(total_bps);
    }

    /// Applies an [`EngineEvent`] directly (useful in `TestBackend` tests and worker updates).
    pub fn apply_engine_event(&mut self, event: EngineEvent) {
        let mut needs_clamp = false;
        match event {
            EngineEvent::TaskAdded {
                task_id,
                namespace,
                kind,
                total_bytes,
                destination: _,
            } => {
                self.live_snapshots
                    .entry(task_id)
                    .or_insert(TaskProgressSnapshot {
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
                    });
            }
            EngineEvent::TaskStateChanged {
                task_id, to, at_ms, ..
            } => {
                if let Some(snap) = self.live_snapshots.get_mut(&task_id) {
                    snap.state = to;
                    snap.updated_at_ms = at_ms;
                }
                if let Some(task) = self.persisted_tasks.get_mut(&task_id) {
                    task.state = to;
                    task.updated_at_ms = at_ms;
                }
                needs_clamp = true;
            }
            EngineEvent::TransferProgress(snap) => {
                let state_changed = self
                    .live_snapshots
                    .get(&snap.task_id)
                    .is_none_or(|prev| prev.state.is_active() != snap.state.is_active());
                if let Some(task) = self.persisted_tasks.get_mut(&snap.task_id) {
                    task.state = snap.state;
                    task.updated_at_ms = snap.updated_at_ms;
                }
                self.live_snapshots.insert(snap.task_id, snap);
                needs_clamp = state_changed;
            }
            EngineEvent::RateLimitWait {
                task_id,
                dc_id,
                peer_id,
                wait_seconds,
                premium,
                kind,
                until_ms,
            } => {
                if self.rate_limits.len() >= MAX_RATE_LIMIT_EVENTS {
                    self.rate_limits.pop_front();
                }
                self.rate_limits.push_back(RateLimitRecord {
                    task_id,
                    dc_id,
                    peer_id,
                    wait_seconds,
                    premium,
                    kind,
                    until_ms,
                });
            }
            EngineEvent::DcPoolMetrics(pool) => {
                self.pool_telemetry = pool;
                needs_clamp = self.active_view == TuiView::Network;
            }
            EngineEvent::LogNotice { message, .. } => {
                self.status = Some(StatusBanner {
                    is_error: false,
                    message: sanitize_single_line(&message),
                });
            }
            EngineEvent::Error { message, .. } => {
                self.status = Some(StatusBanner {
                    is_error: true,
                    message: sanitize_single_line(&message),
                });
            }
        }
        if needs_clamp {
            self.clamp_selections();
        }
    }

    /// Applies an asynchronous [`WorkerUpdate`] to the UI state.
    pub fn apply_worker_update(&mut self, upd: WorkerUpdate) {
        if let WorkerUpdate::EngineEvent(ev) = upd {
            self.apply_engine_event(*ev);
            return;
        }
        match upd {
            WorkerUpdate::EngineEvent(_) => unreachable!(),
            WorkerUpdate::EngineSnapshot(snap) => {
                for t in snap.tasks {
                    self.live_snapshots.insert(t.task_id, t);
                }
                self.pool_telemetry = snap.pool;
            }
            WorkerUpdate::TasksLoaded { namespace, tasks } => {
                if namespace == self.active_namespace {
                    self.persisted_tasks = tasks.into_iter().map(|t| (t.id, t)).collect();
                    for task in self.persisted_tasks.values() {
                        if let Some(snap) = self.live_snapshots.get_mut(&task.id) {
                            if task.updated_at_ms >= snap.updated_at_ms || !task.state.is_active() {
                                snap.state = task.state;
                                snap.updated_at_ms = snap.updated_at_ms.max(task.updated_at_ms);
                            }
                        } else if task.state.is_active() {
                            self.live_snapshots.insert(
                                task.id,
                                TaskProgressSnapshot {
                                    task_id: task.id,
                                    namespace: task.namespace.clone(),
                                    kind: task.kind,
                                    state: task.state,
                                    bytes_done: task.bitmap.completed_bytes(),
                                    total_bytes: task.bitmap.total_size(),
                                    chunks_done: 0,
                                    total_chunks: 0,
                                    bytes_per_sec: 0,
                                    eta_seconds: None,
                                    active_workers: 0,
                                    target_workers: 0,
                                    updated_at_ms: task.updated_at_ms,
                                },
                            );
                        }
                    }
                }
            }
            WorkerUpdate::HistoryLoaded { namespace, history } => {
                if namespace == self.active_namespace {
                    self.history = history;
                }
            }
            WorkerUpdate::DialogsLoaded { dialogs, error } => {
                self.dialogs_loading = false;
                self.dialogs_error = error;
                if !dialogs.is_empty() || self.dialogs_error.is_none() {
                    let prev_by_id: HashMap<i64, ChatEntry> = self
                        .dialogs
                        .drain(..)
                        .map(|e| (e.dialog.peer.id, e))
                        .collect();
                    self.dialogs = dialogs
                        .into_iter()
                        .map(|d| {
                            if let Some(mut existing) = prev_by_id.get(&d.peer.id).cloned() {
                                existing.dialog = d;
                                existing
                            } else {
                                ChatEntry {
                                    dialog: d,
                                    topics: Vec::new(),
                                    messages: Vec::new(),
                                    loaded: false,
                                    loading: false,
                                    error: None,
                                }
                            }
                        })
                        .collect();
                }
            }
            WorkerUpdate::ChatMediaLoaded {
                peer_id,
                topics,
                messages,
                error,
            } => {
                if let Some(entry) = self
                    .dialogs
                    .iter_mut()
                    .find(|d| d.dialog.peer.id == peer_id)
                {
                    entry.loading = false;
                    entry.loaded = error.is_none();
                    entry.topics = topics;
                    entry.messages = messages;
                    entry.error = error;
                }
            }
            WorkerUpdate::NetworkMetricsLoaded {
                pool,
                ntp_offset_ms,
            } => {
                self.pool_telemetry = pool;
                self.ntp_offset_ms = ntp_offset_ms;
            }
            WorkerUpdate::NetworkDiagnosticsLoaded {
                pool,
                ntp_offset_ms,
                doctor,
                error,
            } => {
                self.pool_telemetry = pool;
                self.ntp_offset_ms = ntp_offset_ms;
                if let Some(rep) = doctor {
                    self.doctor_report = Some(*rep);
                }
                self.network_error = error;
            }
            WorkerUpdate::AccountsLoaded {
                accounts,
                namespaces,
                error,
            } => {
                self.accounts_error = error;
                let mut merged: BTreeMap<Namespace, AccountEntry> = BTreeMap::new();
                for ns in namespaces {
                    merged.insert(
                        ns.namespace.clone(),
                        AccountEntry {
                            namespace: ns.namespace,
                            authenticated: false,
                            app_kind: ns.app_kind,
                            home_dc: ns.home_dc,
                            user_id: ns.user_id,
                            username: ns.username,
                        },
                    );
                }
                for acc in accounts {
                    merged.insert(
                        acc.namespace.clone(),
                        AccountEntry {
                            namespace: acc.namespace,
                            authenticated: true,
                            app_kind: acc.app_kind,
                            home_dc: acc.home_dc,
                            user_id: acc.user_id,
                            username: acc.username,
                        },
                    );
                }
                if !merged.contains_key(&self.active_namespace) {
                    merged.insert(
                        self.active_namespace.clone(),
                        AccountEntry {
                            namespace: self.active_namespace.clone(),
                            authenticated: false,
                            app_kind: "builtin".to_string(),
                            home_dc: 0,
                            user_id: None,
                            username: None,
                        },
                    );
                }
                self.accounts = merged.into_values().collect();
            }
            WorkerUpdate::AuthCodeSent(token) => {
                self.auth_modal = Some(AuthModal::CodeInput {
                    token,
                    code: Zeroizing::new(String::new()),
                });
                self.status = Some(StatusBanner {
                    is_error: false,
                    message: "Login code requested; enter code to complete sign-in".to_string(),
                });
            }
            WorkerUpdate::AuthPasswordRequired(challenge) => {
                self.auth_modal = Some(AuthModal::PasswordInput {
                    challenge,
                    password: Zeroizing::new(String::new()),
                });
                self.status = Some(StatusBanner {
                    is_error: false,
                    message: "2FA password required".to_string(),
                });
            }
            WorkerUpdate::AuthQrStep(step) => match step {
                QrStepOutcome::Token {
                    login_url,
                    expires_unix,
                    ..
                } => {
                    self.auth_modal = Some(AuthModal::QrLogin {
                        login_url,
                        expires_unix,
                        status: "Waiting for scan (press Enter to poll, Esc to cancel)".to_string(),
                    });
                }
                QrStepOutcome::PasswordRequired(challenge) => {
                    self.auth_modal = Some(AuthModal::PasswordInput {
                        challenge,
                        password: Zeroizing::new(String::new()),
                    });
                }
                QrStepOutcome::Success(info) => {
                    self.auth_modal = None;
                    self.status = Some(StatusBanner {
                        is_error: false,
                        message: format!(
                            "QR login succeeded for ns '{}' (user {})",
                            info.namespace, info.user_id
                        ),
                    });
                }
            },
            WorkerUpdate::AuthCompleted(info) => {
                self.auth_modal = None;
                self.status = Some(StatusBanner {
                    is_error: false,
                    message: format!(
                        "Authenticated ns '{}' (user {})",
                        info.namespace, info.user_id
                    ),
                });
            }
            WorkerUpdate::TdataInspected(inspection) => {
                if let Some(AuthModal::TdataImport {
                    inspection: slot,
                    selected_account,
                    ..
                }) = self.auth_modal.as_mut()
                {
                    *slot = Some(inspection);
                    *selected_account = 0;
                }
            }
            WorkerUpdate::TdataImported(outcome) => {
                self.auth_modal = None;
                self.status = Some(StatusBanner {
                    is_error: false,
                    message: format!(
                        "Imported tdata account {} into ns '{}'",
                        outcome.session.user_id, outcome.session.namespace
                    ),
                });
            }
            WorkerUpdate::LoggedOut(summary) => {
                self.status = Some(StatusBanner {
                    is_error: false,
                    message: format!(
                        "Logged out ns '{}' (remote={}, local_purged={})",
                        summary.namespace, summary.remote_logged_out, summary.local_purged
                    ),
                });
            }
            WorkerUpdate::StatusBanner { is_error, message } => {
                self.status = Some(StatusBanner {
                    is_error,
                    message: sanitize_single_line(&message),
                });
            }
        }
        self.clamp_selections();
    }

    /// Active transfers shown in View 1 (`Transfers`), sorted deterministically and filtered.
    pub fn filtered_active_transfers(&self) -> Vec<TaskProgressSnapshot> {
        let mut by_id: HashMap<TransferId, TaskProgressSnapshot> = HashMap::new();
        for (id, snap) in &self.live_snapshots {
            if snap.namespace == self.active_namespace && snap.state.is_active() {
                by_id.insert(*id, snap.clone());
            }
        }
        for (id, task) in &self.persisted_tasks {
            if task.namespace == self.active_namespace && task.state.is_active() {
                by_id.entry(*id).or_insert_with(|| TaskProgressSnapshot {
                    task_id: task.id,
                    namespace: task.namespace.clone(),
                    kind: task.kind,
                    state: task.state,
                    bytes_done: task.bitmap.completed_bytes(),
                    total_bytes: task.bitmap.total_size(),
                    chunks_done: 0,
                    total_chunks: 0,
                    bytes_per_sec: 0,
                    eta_seconds: None,
                    active_workers: 0,
                    target_workers: 0,
                    updated_at_ms: task.updated_at_ms,
                });
            }
        }
        let q = self.filter_query.trim().to_ascii_lowercase();
        let mut items: Vec<TaskProgressSnapshot> = by_id
            .into_values()
            .filter(|snap| {
                if q.is_empty() {
                    return true;
                }
                let label = self.task_display_name(snap.task_id).to_ascii_lowercase();
                let id_str = snap.task_id.to_string().to_ascii_lowercase();
                let state_str = snap.state.to_string().to_ascii_lowercase();
                label.contains(&q) || id_str.contains(&q) || state_str.contains(&q)
            })
            .collect();
        items.sort_by_key(|s| (std::cmp::Reverse(s.updated_at_ms), s.task_id));
        items
    }

    /// Queue tasks shown in View 2 (`Queue`), filtered and sorted deterministically.
    pub fn filtered_queue_tasks(&self) -> Vec<&TransferTask> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        let mut items: Vec<&TransferTask> = self
            .persisted_tasks
            .values()
            .filter(|t| t.namespace == self.active_namespace && t.state != TransferState::Completed)
            .filter(|t| {
                if q.is_empty() {
                    return true;
                }
                let name = task_name(t).to_ascii_lowercase();
                let state = t.state.to_string().to_ascii_lowercase();
                let id = t.id.to_string().to_ascii_lowercase();
                name.contains(&q) || state.contains(&q) || id.contains(&q)
            })
            .collect();
        items.sort_by_key(|t| (std::cmp::Reverse(t.updated_at_ms), t.id));
        items
    }

    /// History entries shown in View 3 (`History`), filtered.
    pub fn filtered_history(&self) -> Vec<&TransferHistoryEntry> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        self.history
            .iter()
            .filter(|h| {
                if q.is_empty() {
                    return true;
                }
                let dest = h
                    .destination
                    .as_ref()
                    .map(|p| p.display().to_string().to_ascii_lowercase())
                    .unwrap_or_default();
                let state = h.final_state.to_string().to_ascii_lowercase();
                let err = h
                    .error_summary
                    .as_deref()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                dest.contains(&q) || state.contains(&q) || err.contains(&q)
            })
            .collect()
    }

    /// Dialog entries shown in View 4 (`Chats`), filtered.
    pub fn filtered_dialogs(&self) -> Vec<&ChatEntry> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        self.dialogs
            .iter()
            .filter(|d| {
                if q.is_empty() {
                    return true;
                }
                let title = d.dialog.title.to_ascii_lowercase();
                let uname = d
                    .dialog
                    .username
                    .as_deref()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                title.contains(&q) || uname.contains(&q)
            })
            .collect()
    }

    /// Account entries shown in View 6 (`Accounts`), filtered.
    pub fn filtered_accounts(&self) -> Vec<&AccountEntry> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        self.accounts
            .iter()
            .filter(|a| {
                if q.is_empty() {
                    return true;
                }
                let ns = a.namespace.as_str().to_ascii_lowercase();
                let uname = a.username.as_deref().unwrap_or("").to_ascii_lowercase();
                ns.contains(&q) || uname.contains(&q)
            })
            .collect()
    }

    /// Resolves a human-friendly name for `task_id`.
    pub fn task_display_name(&self, task_id: TransferId) -> String {
        if let Some(task) = self.persisted_tasks.get(&task_id) {
            return task_name(task);
        }
        format!("task-{}", &task_id.to_string()[..8])
    }

    /// Returns the currently selected `TransferId` in `Transfers` or `Queue`.
    pub fn selected_task_id(&self) -> Option<TransferId> {
        match self.active_view {
            TuiView::Transfers => self
                .filtered_active_transfers()
                .get(self.transfers_selected)
                .map(|s| s.task_id),
            TuiView::Queue => self
                .filtered_queue_tasks()
                .get(self.queue_selected)
                .map(|t| t.id),
            _ => None,
        }
    }

    /// Moves selection in the active view by `delta` (`+1`, `-1`, etc.).
    pub fn move_selection(&mut self, delta: isize) {
        let len = self.current_list_len();
        let cur = self.current_selection_mut();
        if len == 0 {
            *cur = 0;
            return;
        }
        let next = (*cur as isize + delta).clamp(0, (len - 1) as isize) as usize;
        *cur = next;
        if self.active_view == TuiView::Chats && self.chats_focus == ChatsPaneFocus::ChatsList {
            self.media_selected = 0;
        }
    }

    /// Jumps to top (`0`) or bottom (`len - 1`) of the active list.
    pub fn jump_selection(&mut self, to_end: bool) {
        let len = self.current_list_len();
        let cur = self.current_selection_mut();
        *cur = if to_end && len > 0 { len - 1 } else { 0 };
        if self.active_view == TuiView::Chats && self.chats_focus == ChatsPaneFocus::ChatsList {
            self.media_selected = 0;
        }
    }

    /// Total rendered diagnostic lines in the `Network` view, matching `ui::network::render`.
    pub fn network_line_count(&self) -> usize {
        let diag_lines = if self.doctor_report.is_some() {
            3
        } else if self.network_error.is_some() {
            1
        } else {
            0
        };
        2 + diag_lines
            + self.pool_telemetry.lanes_per_dc.len()
            + self.pool_telemetry.active_cooldowns.len()
            + self.rate_limits.len()
    }

    pub(crate) fn clamp_selections(&mut self) {
        let q = self.filter_query.trim().to_ascii_lowercase();

        let active_len = self.active_transfer_count(&q);
        self.transfers_selected = clamp_index(self.transfers_selected, active_len);

        let queue_len = self.queue_task_count(&q);
        self.queue_selected = clamp_index(self.queue_selected, queue_len);

        let history_len = self.history_count(&q);
        self.history_selected = clamp_index(self.history_selected, history_len);

        let dialogs_len = self.dialog_count(&q);
        self.chats_selected = clamp_index(self.chats_selected, dialogs_len);

        let media_len = self.selected_dialog_media_count(&q);
        self.media_selected = clamp_index(self.media_selected, media_len);

        let net_len = self.network_line_count();
        self.network_selected = clamp_index(self.network_selected, net_len);

        let acc_len = self.account_count(&q);
        self.accounts_selected = clamp_index(self.accounts_selected, acc_len);
    }

    fn current_list_len(&self) -> usize {
        let q = self.filter_query.trim().to_ascii_lowercase();
        match self.active_view {
            TuiView::Transfers => self.active_transfer_count(&q),
            TuiView::Queue => self.queue_task_count(&q),
            TuiView::History => self.history_count(&q),
            TuiView::Chats => match self.chats_focus {
                ChatsPaneFocus::ChatsList => self.dialog_count(&q),
                ChatsPaneFocus::MediaList => self.selected_dialog_media_count(&q),
            },
            TuiView::Network => self.network_line_count(),
            TuiView::Accounts => self.account_count(&q),
        }
    }

    fn active_transfer_count(&self, q_lower: &str) -> usize {
        let from_live = self
            .live_snapshots
            .iter()
            .filter(|(id, snap)| {
                snap.namespace == self.active_namespace
                    && snap.state.is_active()
                    && self.task_matches_filter(q_lower, **id, snap.state)
            })
            .count();
        let from_persisted = self
            .persisted_tasks
            .iter()
            .filter(|(id, task)| {
                !self.live_snapshots.contains_key(id)
                    && task.namespace == self.active_namespace
                    && task.state.is_active()
                    && self.task_matches_filter(q_lower, **id, task.state)
            })
            .count();
        from_live + from_persisted
    }

    fn queue_task_count(&self, q_lower: &str) -> usize {
        self.persisted_tasks
            .values()
            .filter(|t| {
                t.namespace == self.active_namespace
                    && t.state != TransferState::Completed
                    && (q_lower.is_empty()
                        || contains_ascii_ci(&task_name(t), q_lower)
                        || contains_ascii_ci(state_label(t.state), q_lower)
                        || contains_ascii_ci(&t.id.to_string(), q_lower))
            })
            .count()
    }

    fn history_count(&self, q_lower: &str) -> usize {
        if q_lower.is_empty() {
            return self.history.len();
        }
        self.history
            .iter()
            .filter(|h| {
                let dest_match = h
                    .destination
                    .as_ref()
                    .is_some_and(|p| contains_ascii_ci(&p.display().to_string(), q_lower));
                let state_match = contains_ascii_ci(state_label(h.final_state), q_lower);
                let err_match = h
                    .error_summary
                    .as_deref()
                    .is_some_and(|e| contains_ascii_ci(e, q_lower));
                dest_match || state_match || err_match
            })
            .count()
    }

    fn dialog_count(&self, q_lower: &str) -> usize {
        if q_lower.is_empty() {
            return self.dialogs.len();
        }
        self.dialogs
            .iter()
            .filter(|d| dialog_matches_query(d, q_lower))
            .count()
    }

    fn selected_dialog_media_count(&self, q_lower: &str) -> usize {
        let entry = if q_lower.is_empty() {
            self.dialogs.get(self.chats_selected)
        } else {
            self.dialogs
                .iter()
                .filter(|d| dialog_matches_query(d, q_lower))
                .nth(self.chats_selected)
        };
        entry.map_or(0, |d| {
            d.messages.iter().filter(|m| m.media.is_some()).count()
        })
    }

    fn account_count(&self, q_lower: &str) -> usize {
        if q_lower.is_empty() {
            return self.accounts.len();
        }
        self.accounts
            .iter()
            .filter(|a| {
                contains_ascii_ci(a.namespace.as_str(), q_lower)
                    || a.username
                        .as_deref()
                        .is_some_and(|u| contains_ascii_ci(u, q_lower))
            })
            .count()
    }

    fn task_matches_filter(&self, q_lower: &str, id: TransferId, state: TransferState) -> bool {
        if q_lower.is_empty() {
            return true;
        }
        contains_ascii_ci(&self.task_display_name(id), q_lower)
            || contains_ascii_ci(state_label(state), q_lower)
            || contains_ascii_ci(&id.to_string(), q_lower)
    }

    fn current_selection_mut(&mut self) -> &mut usize {
        match self.active_view {
            TuiView::Transfers => &mut self.transfers_selected,
            TuiView::Queue => &mut self.queue_selected,
            TuiView::History => &mut self.history_selected,
            TuiView::Chats => match self.chats_focus {
                ChatsPaneFocus::ChatsList => &mut self.chats_selected,
                ChatsPaneFocus::MediaList => &mut self.media_selected,
            },
            TuiView::Network => &mut self.network_selected,
            TuiView::Accounts => &mut self.accounts_selected,
        }
    }
}

fn clamp_index(idx: usize, len: usize) -> usize {
    if len == 0 { 0 } else { idx.min(len - 1) }
}

const fn state_label(state: TransferState) -> &'static str {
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

fn dialog_matches_query(d: &ChatEntry, q_lower: &str) -> bool {
    contains_ascii_ci(&d.dialog.title, q_lower)
        || d.dialog
            .username
            .as_deref()
            .is_some_and(|u| contains_ascii_ci(u, q_lower))
}

fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    let nb = needle_lower.as_bytes();
    let hb = haystack.as_bytes();
    if nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|win| win.eq_ignore_ascii_case(nb))
}

/// Derives a safe display name for a [`TransferTask`].
pub fn task_name(task: &TransferTask) -> String {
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
    match task.kind {
        TransferKind::Download => format!("dl-{}", &task.id.to_string()[..8]),
        TransferKind::Upload => format!("up-{}", &task.id.to_string()[..8]),
        TransferKind::Forward => format!("fwd-{}", &task.id.to_string()[..8]),
    }
}

/// Derives a display filename for a [`MessageSummary`] attachment.
pub fn message_media_name(msg: &MessageSummary) -> String {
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
