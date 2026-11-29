mod selection;
pub mod types;

use std::collections::{BTreeMap, HashMap, VecDeque};

use tdl_core::{Namespace, TransferId, TransferState, TransferTask};
use tdl_engine::{DcPoolTelemetry, DoctorReport, EngineEvent, QrStepOutcome, TaskProgressSnapshot};
use tdl_protocol::PeerIdKind;
use tdl_storage::TransferHistoryEntry;
use zeroize::Zeroizing;

use crate::config::{TuiConfig, TuiView};
use crate::text::sanitize_single_line;
use crate::theme::TuiTheme;

pub use types::{
    AccountEntry, AuthModal, ChatEntry, ChatsPaneFocus, RateLimitRecord, RenderHitboxes,
    StatusBanner, UiCommand, WorkerUpdate, message_media_name, task_name,
};

/// Maximum number of throughput samples retained for the Network sparkline.
const MAX_THROUGHPUT_SAMPLES: usize = 60;
/// Maximum number of rate-limit events retained in diagnostics history.
const MAX_RATE_LIMIT_EVENTS: usize = 50;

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

    // Suppresses un-namespaced telemetry from the previous engine until the switched namespace confirms.
    pending_namespace_switch: bool,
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
            show_transfer_detail: true,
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
            pending_namespace_switch: false,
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

    /// Clears cached per-account data (`dialogs`, `messages`, `history`, `persisted_tasks`,
    /// `live_snapshots`, `pool_telemetry`, `rate_limits`, `doctor_report`, modals) for the
    /// active namespace so private metadata never leaks across accounts.
    fn clear_active_account_data(&mut self, loading_dialogs: bool) {
        let ns = &self.active_namespace;
        self.live_snapshots.retain(|_, s| &s.namespace == ns);
        self.persisted_tasks.clear();
        self.history.clear();
        self.dialogs.clear();
        self.dialogs_loading = loading_dialogs;
        self.dialogs_error = None;
        self.chats_focus = ChatsPaneFocus::ChatsList;
        self.auth_modal = None;
        self.pool_telemetry = DcPoolTelemetry::default();
        self.ntp_offset_ms = None;
        self.doctor_report = None;
        self.network_error = None;
        self.throughput_history = VecDeque::from([0]);
        self.rate_limits.clear();
        self.accounts_error = None;
        self.transfers_selected = 0;
        self.queue_selected = 0;
        self.history_selected = 0;
        self.chats_selected = 0;
        self.media_selected = 0;
        self.network_selected = 0;
    }

    /// Switches the active account namespace, purging cached per-account UI state
    /// (`dialogs`, `messages`, `history`, `persisted_tasks`, modals) so private data
    /// from the previous namespace never leaks across accounts.
    pub fn switch_namespace(&mut self, ns: Namespace) -> UiCommand {
        self.active_namespace = ns.clone();
        self.pending_namespace_switch = true;
        self.clear_active_account_data(true);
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
            .filter(|s| s.namespace == self.active_namespace && s.state.is_active())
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
                if namespace != self.active_namespace {
                    return;
                }
                self.pending_namespace_switch = false;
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
                    if to != TransferState::Running {
                        snap.bytes_per_sec = 0;
                        snap.active_workers = 0;
                    }
                }
                if let Some(task) = self.persisted_tasks.get_mut(&task_id) {
                    task.state = to;
                    task.updated_at_ms = at_ms;
                }
                needs_clamp = true;
            }
            EngineEvent::TransferProgress(snap) => {
                if snap.namespace != self.active_namespace {
                    return;
                }
                self.pending_namespace_switch = false;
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
                if self.pending_namespace_switch {
                    return;
                }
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
                if self.pending_namespace_switch {
                    return;
                }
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
                    if t.namespace == self.active_namespace {
                        self.live_snapshots.insert(t.task_id, t);
                    }
                }
                if !self.pending_namespace_switch {
                    self.pool_telemetry = snap.pool;
                }
            }
            WorkerUpdate::TasksLoaded { namespace, tasks } => {
                if namespace == self.active_namespace {
                    self.pending_namespace_switch = false;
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
                    self.pending_namespace_switch = false;
                    self.history = history;
                }
            }
            WorkerUpdate::DialogsLoaded {
                namespace,
                dialogs,
                error,
            } => {
                if namespace != self.active_namespace {
                    return;
                }
                self.pending_namespace_switch = false;
                self.dialogs_loading = false;
                self.dialogs_error = error;
                if !dialogs.is_empty() || self.dialogs_error.is_none() {
                    let prev_by_peer: HashMap<(PeerIdKind, i64), ChatEntry> = self
                        .dialogs
                        .drain(..)
                        .map(|e| ((e.dialog.peer.kind, e.dialog.peer.id), e))
                        .collect();
                    self.dialogs = dialogs
                        .into_iter()
                        .map(|d| {
                            if let Some(mut existing) =
                                prev_by_peer.get(&(d.peer.kind, d.peer.id)).cloned()
                            {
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
                } else if let Some(ref err) = self.dialogs_error {
                    self.status = Some(StatusBanner {
                        is_error: true,
                        message: format!("Refresh dialogs failed: {}", sanitize_single_line(err)),
                    });
                }
            }
            WorkerUpdate::ChatMediaLoaded {
                namespace,
                peer,
                topics,
                messages,
                error,
            } => {
                if namespace != self.active_namespace {
                    return;
                }
                self.pending_namespace_switch = false;
                if let Some(entry) = self
                    .dialogs
                    .iter_mut()
                    .find(|d| d.dialog.peer.kind == peer.kind && d.dialog.peer.id == peer.id)
                {
                    entry.loading = false;
                    entry.loaded = error.is_none();
                    entry.topics = topics;
                    entry.messages = messages;
                    entry.error = error;
                }
            }
            WorkerUpdate::NetworkMetricsLoaded {
                namespace,
                pool,
                ntp_offset_ms,
            } => {
                if namespace != self.active_namespace {
                    return;
                }
                self.pending_namespace_switch = false;
                self.pool_telemetry = pool;
                self.ntp_offset_ms = ntp_offset_ms;
            }
            WorkerUpdate::NetworkDiagnosticsLoaded {
                namespace,
                pool,
                ntp_offset_ms,
                doctor,
                error,
            } => {
                if namespace != self.active_namespace {
                    return;
                }
                self.pending_namespace_switch = false;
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
            WorkerUpdate::NamespaceSwitchFailed {
                active_namespace,
                message,
            } => {
                self.active_namespace = active_namespace;
                self.pending_namespace_switch = false;
                self.dialogs_loading = false;
                self.status = Some(StatusBanner {
                    is_error: true,
                    message: sanitize_single_line(&message),
                });
            }
            WorkerUpdate::AuthCodeSent { namespace, token } => {
                if namespace != self.active_namespace {
                    return;
                }
                self.show_help = false;
                self.auth_modal = Some(AuthModal::CodeInput {
                    token,
                    code: Zeroizing::new(String::new()),
                });
                self.status = Some(StatusBanner {
                    is_error: false,
                    message: "Login code requested; enter code to complete sign-in".to_string(),
                });
            }
            WorkerUpdate::AuthPasswordRequired {
                namespace,
                challenge,
            } => {
                if namespace != self.active_namespace {
                    return;
                }
                self.show_help = false;
                self.auth_modal = Some(AuthModal::PasswordInput {
                    challenge,
                    password: Zeroizing::new(String::new()),
                });
                self.status = Some(StatusBanner {
                    is_error: false,
                    message: "2FA password required".to_string(),
                });
            }
            WorkerUpdate::AuthQrStep { namespace, step } => {
                if namespace != self.active_namespace {
                    return;
                }
                match step {
                    QrStepOutcome::Token {
                        login_url,
                        expires_unix,
                        ..
                    } => {
                        self.show_help = false;
                        self.auth_modal = Some(AuthModal::QrLogin {
                            login_url,
                            expires_unix,
                            status: "Waiting for scan (press Enter to poll, Esc to cancel)"
                                .to_string(),
                        });
                    }
                    QrStepOutcome::PasswordRequired(challenge) => {
                        self.show_help = false;
                        self.auth_modal = Some(AuthModal::PasswordInput {
                            challenge,
                            password: Zeroizing::new(String::new()),
                        });
                    }
                    QrStepOutcome::Success(info) => {
                        self.auth_modal = None;
                        self.dialogs_error = None;
                        self.status = Some(StatusBanner {
                            is_error: false,
                            message: format!(
                                "QR login succeeded for ns '{}' (user {})",
                                info.namespace, info.user_id
                            ),
                        });
                    }
                }
            }
            WorkerUpdate::AuthCompleted(info) => {
                if info.namespace == self.active_namespace {
                    self.auth_modal = None;
                    self.dialogs_error = None;
                }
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
                if outcome.session.namespace == self.active_namespace {
                    self.auth_modal = None;
                }
                self.status = Some(StatusBanner {
                    is_error: false,
                    message: format!(
                        "Imported tdata account {} into ns '{}'",
                        outcome.session.user_id, outcome.session.namespace
                    ),
                });
            }
            WorkerUpdate::LoggedOut(summary) => {
                if summary.namespace == self.active_namespace {
                    self.live_snapshots.clear();
                    self.clear_active_account_data(false);
                }
                self.status = Some(StatusBanner {
                    is_error: false,
                    message: format!(
                        "Logged out ns '{}' (remote={}, local_purged={})",
                        summary.namespace, summary.remote_logged_out, summary.local_purged
                    ),
                });
            }
            WorkerUpdate::StatusBanner { is_error, message } => {
                let clean = sanitize_single_line(&message);
                if is_error
                    && let Some(AuthModal::QrLogin { status, .. }) = self.auth_modal.as_mut()
                {
                    *status = clean.clone();
                }
                self.status = Some(StatusBanner {
                    is_error,
                    message: clean,
                });
            }
        }
        self.clamp_selections();
    }
}

#[cfg(test)]
mod tests {
    use tdl_protocol::{DialogSummary, MessageSummary, PeerIdKind, PeerRefData};

    use super::*;
    use crate::config::TuiColorMode;

    #[test]
    fn dialogs_and_chat_media_key_by_peer_kind_and_id() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let user_peer = PeerRefData {
            id: 2001,
            kind: PeerIdKind::User,
            access_hash: Some(11),
        };
        let chan_peer = PeerRefData {
            id: 2001,
            kind: PeerIdKind::Channel,
            access_hash: Some(22),
        };

        app.apply_worker_update(WorkerUpdate::DialogsLoaded {
            namespace: Namespace::default(),
            dialogs: vec![
                DialogSummary {
                    peer: user_peer.clone(),
                    title: "User 2001".to_string(),
                    username: None,
                    is_forum: false,
                    is_broadcast: false,
                    is_megagroup: false,
                    noforwards: false,
                    top_message: 1,
                },
                DialogSummary {
                    peer: chan_peer.clone(),
                    title: "Channel 2001".to_string(),
                    username: None,
                    is_forum: false,
                    is_broadcast: true,
                    is_megagroup: false,
                    noforwards: false,
                    top_message: 1,
                },
            ],
            error: None,
        });

        app.apply_worker_update(WorkerUpdate::ChatMediaLoaded {
            namespace: Namespace::default(),
            peer: chan_peer.clone(),
            topics: Vec::new(),
            messages: vec![MessageSummary {
                id: 99,
                peer: chan_peer,
                from_id: None,
                reply_to_msg_id: None,
                reply_to_top_id: None,
                grouped_id: None,
                date: 1_700_000_000,
                text: "channel msg".to_string(),
                media: None,
                views: None,
                forwards: None,
                mentioned: false,
                silent: false,
                from_scheduled: false,
                pinned: false,
                noforwards: false,
                entities: Vec::new(),
                raw_json: None,
            }],
            error: None,
        });

        assert!(!app.dialogs[0].loaded, "User 2001 must remain unloaded");
        assert!(app.dialogs[0].messages.is_empty());
        assert!(app.dialogs[1].loaded, "Channel 2001 must receive messages");
        assert_eq!(app.dialogs[1].messages.len(), 1);
        assert_eq!(app.dialogs[1].dialog.peer, user_peer_or_chan(true));
    }

    const fn user_peer_or_chan(is_chan: bool) -> PeerRefData {
        PeerRefData {
            id: 2001,
            kind: if is_chan {
                PeerIdKind::Channel
            } else {
                PeerIdKind::User
            },
            access_hash: Some(if is_chan { 22 } else { 11 }),
        }
    }
}
