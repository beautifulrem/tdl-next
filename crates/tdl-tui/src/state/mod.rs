mod auth;
mod media;
mod selection;
mod transfers;
mod types;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Instant;

use tdl_core::{Namespace, TransferId, TransferState, TransferTask};
use tdl_engine::{DcPoolTelemetry, DoctorReport, TaskProgressSnapshot};
use tdl_protocol::PeerIdKind;
use tdl_storage::TransferHistoryEntry;

use crate::config::{TuiConfig, TuiView};
use crate::text::sanitize_single_line;
use crate::theme::TuiTheme;

pub use types::{
    AccountEntry, AuthModal, ChatEntry, ChatsPaneFocus, RateLimitRecord, Redacted, RenderHitboxes,
    StatusBanner, UiCommand, UpdateOffer, UpdatePhase, UpdateState, WorkerUpdate,
};
pub(crate) use types::{message_media_name, task_label, task_name};

/// Throughput samples kept for the Network chart, one per tick: enough to fill a wide
/// terminal at two samples per cell.
const MAX_THROUGHPUT_SAMPLES: usize = 600;
/// Info toasts stay for about five seconds at the default 100 ms tick; errors stay until replaced.
const TOAST_TICKS: u64 = 50;
/// Maximum number of rate-limit events retained in diagnostics history.
const MAX_RATE_LIMIT_EVENTS: usize = 50;

/// Synchronous state machine and view-model for the fullscreen TUI.
#[derive(Debug)]
pub struct TuiApp {
    pub config: TuiConfig,
    pub theme: TuiTheme,
    pub active_view: TuiView,
    pub active_namespace: Namespace,

    // Overlay & filter state
    pub show_help: bool,
    /// Monotonic counter tagging each interactive auth request so stale replies are ignored.
    pub(crate) auth_req_seq: u64,
    /// Pending sign-in step, including an automatic QR poll. Esc can still close the modal.
    pub(crate) auth_req: Option<u64>,
    /// Token identifying the currently open QR login session for periodic background polls.
    pub(crate) qr_poll_token: u64,
    pub filter_active: bool,
    pub filter_query: String,
    pub(crate) media_filter_query: String,
    pub auth_modal: Option<AuthModal>,
    pub status: Option<StatusBanner>,
    /// A newer release on offer; it outlives account switches.
    pub update: Option<UpdateState>,
    /// The update dialog is open.
    pub show_update: bool,
    /// The info toast on screen and the tick it appeared on.
    toast: Option<(String, u64)>,
    pub show_transfer_detail: bool,

    // View 1 & 2: Transfers & Queue
    pub live_snapshots: HashMap<TransferId, TaskProgressSnapshot>,
    pub persisted_tasks: HashMap<TransferId, TransferTask>,
    external_transfer_samples: HashMap<TransferId, (u64, Instant)>,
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
    pub(crate) chats_top: usize,
    pub(crate) media_top: usize,
    media_goal: Option<media::MediaGoal>,
    media_index: Option<selection::MediaIndex>,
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
    pub(crate) account_revisions: HashMap<Namespace, tdl_storage::SessionRevision>,
    pub accounts_error: Option<String>,
    pub accounts_selected: usize,

    // Hitboxes recorded by `render()`
    pub hitboxes: RenderHitboxes,

    /// Ticks since start; drives spinners.
    pub ticks: u64,
    pub(crate) fx: crate::fx::Fx,
    pub(crate) fx_regions: crate::fx::Regions,
    /// The last status message an effect has seen, to spot new toasts.
    fx_toast_seen: Option<String>,
    /// A transfer finished since the queue was last idle.
    fx_completed: bool,
    /// Cached Unicode QR code rows for the current `AuthModal::QrLogin` URL so rendering
    /// does not re-encode the matrix every tick.
    qr_cache: Option<(Redacted<String>, Vec<String>)>,

    /// The namespace a switch left, until the switched namespace confirms. Meanwhile
    /// un-namespaced telemetry from the previous engine is suppressed and further switches
    /// wait; a switch command that never reached the worker restores it.
    pub(crate) switching_from: Option<Namespace>,
    /// Ignore responses from an obsolete backend until an explicit reopen succeeds.
    pub(crate) session_changed: bool,
}

impl TuiApp {
    /// Initializes a new [`TuiApp`] from `config` and resolved `theme`.
    pub fn new(config: TuiConfig, theme: TuiTheme) -> Self {
        let active_view = config.initial_view;
        let active_namespace = config.namespace.clone();
        let initial_account = AccountEntry::signed_out(active_namespace.clone());
        Self {
            config,
            theme,
            active_view,
            active_namespace,
            show_help: false,
            filter_active: false,
            filter_query: String::new(),
            media_filter_query: String::new(),
            auth_modal: None,
            status: None,
            update: None,
            show_update: false,
            toast: None,
            show_transfer_detail: true,
            auth_req_seq: 0,
            auth_req: None,
            qr_poll_token: 0,
            ticks: 0,
            fx: crate::fx::Fx::default(),
            fx_regions: crate::fx::Regions::default(),
            fx_toast_seen: None,
            fx_completed: false,
            qr_cache: None,
            live_snapshots: HashMap::new(),
            persisted_tasks: HashMap::new(),
            external_transfer_samples: HashMap::new(),
            transfers_selected: 0,
            queue_selected: 0,
            history: Vec::new(),
            history_selected: 0,
            dialogs: Vec::new(),
            dialogs_loading: false,
            dialogs_error: None,
            chats_selected: 0,
            media_selected: 0,
            chats_top: 0,
            media_top: 0,
            media_goal: None,
            media_index: None,
            chats_focus: ChatsPaneFocus::ChatsList,
            pool_telemetry: DcPoolTelemetry::default(),
            ntp_offset_ms: None,
            doctor_report: None,
            network_error: None,
            throughput_history: VecDeque::from([0]),
            rate_limits: VecDeque::new(),
            network_selected: 0,
            accounts: vec![initial_account],
            account_revisions: HashMap::new(),
            accounts_error: None,
            accounts_selected: 0,
            hitboxes: RenderHitboxes::default(),
            switching_from: None,
            session_changed: false,
        }
    }

    /// Switches to `view`, dropping the previous view's list filter, and clamps selection indices.
    pub fn set_view(&mut self, view: TuiView) -> Option<UiCommand> {
        if view != self.active_view {
            self.media_goal = None;
            self.media_index = None;
            self.filter_active = false;
            self.filter_query.clear();
            self.media_filter_query.clear();
            self.fx.view_changed();
        }
        self.active_view = view;
        self.clamp_active_selection();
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

    /// Clears cached per-account data (`dialogs` with their messages, `history`,
    /// `persisted_tasks`, other accounts' `live_snapshots`, network diagnostics, modals) so
    /// private metadata never leaks across accounts.
    fn clear_active_account_data(&mut self, loading_dialogs: bool) {
        let ns = &self.active_namespace;
        self.live_snapshots.retain(|_, s| &s.namespace == ns);
        self.persisted_tasks.clear();
        self.external_transfer_samples.clear();
        self.history.clear();
        self.dialogs.clear();
        self.media_goal = None;
        self.media_index = None;
        self.media_filter_query.clear();
        self.dialogs_loading = loading_dialogs;
        self.dialogs_error = None;
        self.chats_focus = ChatsPaneFocus::ChatsList;
        self.clear_auth_modal();
        self.fx_completed = false;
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
        self.chats_top = 0;
        self.media_top = 0;
        self.network_selected = 0;
    }

    /// Switches the active account namespace, purging cached per-account UI state
    /// (`dialogs` with their messages, `history`, `persisted_tasks`, modals) so private data
    /// from the previous namespace never leaks across accounts.
    pub fn switch_namespace(&mut self, ns: Namespace) -> UiCommand {
        let previous = std::mem::replace(&mut self.active_namespace, ns.clone());
        // A switch made while another is pending keeps the namespace the worker still runs.
        self.switching_from.get_or_insert(previous);
        self.clear_active_account_data(true);
        self.set_status(false, &format!("Switched active namespace to '{ns}'"));
        self.clamp_active_selection();
        UiCommand::SwitchNamespace(ns)
    }

    pub(crate) fn command_not_sent(&mut self, command: UiCommand, worker_closed: bool) {
        match command {
            UiCommand::SwitchNamespace(_) => {
                self.namespace_switch_not_sent();
                if !worker_closed {
                    return;
                }
            }
            UiCommand::LoadDialogs => self.dialogs_loading = false,
            UiCommand::LoadChatMedia { peer, .. } => {
                self.media_goal = None;
                if let Some(entry) = self.dialog_mut(&peer) {
                    entry.loading = false;
                }
            }
            cmd if cmd.auth_req_id().is_some() => {
                if cmd.auth_req_id() == self.auth_req {
                    self.auth_req = None;
                }
            }
            UiCommand::InstallUpdate { version } => {
                if let Some(update) = self.update.as_mut().filter(|u| {
                    u.offer.latest == version && matches!(u.phase, UpdatePhase::Installing)
                }) {
                    update.phase = UpdatePhase::Offered;
                }
            }
            _ => {}
        }
        self.set_status(
            true,
            if worker_closed {
                "Worker disconnected; restart the TUI to retry"
            } else {
                "Worker queue busy; please retry action"
            },
        );
    }

    /// Undoes [`Self::switch_namespace`] when its command never reached the worker, which
    /// therefore still runs the namespace the switch left.
    fn namespace_switch_not_sent(&mut self) {
        let Some(previous) = self.switching_from.take() else {
            return;
        };
        let target = std::mem::replace(&mut self.active_namespace, previous);
        // Nothing will answer the dialog load the switch started.
        self.dialogs_loading = false;
        self.set_status(
            true,
            &format!("Worker queue busy; did not switch to '{target}', please retry"),
        );
    }

    /// Periodic tick hook: advances the tick count behind spinners, samples throughput for
    /// the Network chart and starts the fireworks once the last active transfer finishes.
    /// Returns true when an info toast expired, so the caller redraws.
    pub fn on_tick(&mut self) -> bool {
        self.ticks = self.ticks.wrapping_add(1);
        let info = self
            .status
            .as_ref()
            .filter(|b| !b.is_error)
            .map(|b| &b.message);
        let mut expired = false;
        match (&self.toast, info) {
            (Some((shown, since)), Some(msg)) if shown == msg => {
                if self.ticks.wrapping_sub(*since) >= TOAST_TICKS {
                    self.status = None;
                    self.toast = None;
                    expired = true;
                }
            }
            (_, msg) => self.toast = msg.map(|m| (m.clone(), self.ticks)),
        }
        let total_bps = self.total_speed();
        if self.throughput_history.len() >= MAX_THROUGHPUT_SAMPLES {
            self.throughput_history.pop_front();
        }
        self.throughput_history.push_back(total_bps);
        if self.fx_completed
            && !self
                .live_snapshots
                .values()
                .any(|s| s.namespace == self.active_namespace && s.state.is_active())
        {
            self.fx_completed = false;
            self.fx.fireworks();
        }
        expired
    }

    /// Starts the startup banner animation, showing `version` under the title.
    pub fn start_splash(&mut self, version: &str) {
        self.fx
            .start_splash(tdl_core::brand::LABEL, version, tdl_core::brand::TAGLINE);
    }

    /// Turns on in-app motion (view transitions, toasts, fireworks, plasma).
    pub fn enable_effects(&mut self) {
        self.fx.enable();
    }

    /// Notes effect triggers that only show up in rendered state; called once per frame.
    pub(crate) fn observe_for_effects(&mut self) {
        let msg = self.status.as_ref().map(|b| &b.message);
        if msg != self.fx_toast_seen.as_ref() {
            self.fx_toast_seen = msg.cloned();
            if msg.is_some() {
                self.fx.toast_shown();
            }
        }
    }

    /// Moves effect time forward; the run loop calls this at frame pace while
    /// an effect is live.
    pub fn advance_effects(&mut self, dt: std::time::Duration) {
        self.fx.advance(dt);
    }

    /// Whether the visible screen shows a spinner that needs a redraw every tick.
    pub fn is_animating(&self) -> bool {
        if self
            .update
            .as_ref()
            .is_some_and(|u| u.phase == UpdatePhase::Installing)
        {
            return true;
        }
        match self.active_view {
            TuiView::Transfers | TuiView::Queue => self.live_snapshots.values().any(|s| {
                s.namespace == self.active_namespace
                    && matches!(s.state, TransferState::Running | TransferState::Resolving)
            }),
            TuiView::Chats => self.dialogs_loading || self.dialogs.iter().any(|d| d.loading),
            _ => self.auth_pending(),
        }
    }

    /// Shows `message` in the status banner, flattened to one line.
    pub(crate) fn set_status(&mut self, is_error: bool, message: &str) {
        self.toast = None;
        self.status = Some(StatusBanner {
            is_error,
            message: sanitize_single_line(message),
        });
    }

    pub(crate) fn dialog_mut(
        &mut self,
        peer: &tdl_protocol::PeerRefData,
    ) -> Option<&mut ChatEntry> {
        self.dialogs
            .iter_mut()
            .find(|d| d.dialog.peer.kind == peer.kind && d.dialog.peer.id == peer.id)
    }

    /// Applies an asynchronous [`WorkerUpdate`] to the UI state.
    pub fn apply_worker_update(&mut self, upd: WorkerUpdate) {
        if self.session_changed
            && !matches!(
                &upd,
                WorkerUpdate::SessionOpened { .. }
                    | WorkerUpdate::NamespaceSwitchFailed { .. }
                    | WorkerUpdate::UpdateAvailable(_)
                    | WorkerUpdate::UpdateInstalled { .. }
                    | WorkerUpdate::UpdateFailed { .. }
            )
        {
            return;
        }
        if let Some(namespace) = upd.namespace() {
            if *namespace != self.active_namespace {
                return;
            }
            self.switching_from = None;
        }
        match upd {
            WorkerUpdate::SessionChanged { .. } => {
                self.session_changed = true;
                self.clear_active_account_data(false);
                self.live_snapshots.clear();
                self.accounts.clear();
                self.account_revisions.clear();
                self.accounts_selected = 0;
                self.show_transfer_detail = false;
                self.show_help = false;
                self.show_update = false;
                self.filter_query.clear();
                self.filter_active = false;
                self.status = None;
                self.toast = None;
            }
            WorkerUpdate::SessionOpened { .. } => {
                if self.session_changed {
                    self.session_changed = false;
                    self.set_status(false, "Account reopened");
                }
            }
            WorkerUpdate::EngineEvent(ev) => return self.apply_engine_event(*ev),
            WorkerUpdate::AuthFailed {
                req_id, message, ..
            } => self.apply_auth_failed(req_id, message),
            WorkerUpdate::AuthCodeSent { req_id, token, .. } => {
                self.apply_auth_code_sent(req_id, token);
            }
            WorkerUpdate::AuthPasswordRequired {
                req_id, challenge, ..
            } => {
                self.apply_auth_password_required(req_id, challenge);
            }
            WorkerUpdate::AuthQrStep { req_id, step, .. } => self.apply_qr_step(req_id, step),
            WorkerUpdate::AuthCompleted { req_id, info } => self.apply_auth_completed(req_id, info),
            WorkerUpdate::TdataInspected {
                req_id, inspection, ..
            } => self.apply_tdata_inspected(req_id, inspection),
            WorkerUpdate::TdataImported { req_id, outcome } => {
                self.apply_tdata_imported(req_id, outcome)
            }
            WorkerUpdate::EngineSnapshot(snap) => self.apply_engine_snapshot(*snap),
            WorkerUpdate::ProgressResync { snapshot, .. } => self.resync_progress(*snapshot),
            WorkerUpdate::TasksLoaded { tasks, .. } => {
                self.apply_tasks_loaded_at(tasks, Instant::now());
            }
            WorkerUpdate::HistoryLoaded { history, .. } => self.history = history,
            WorkerUpdate::DialogsLoaded { dialogs, error, .. } => {
                self.apply_dialogs_loaded(dialogs, error);
            }
            WorkerUpdate::ChatMediaLoaded {
                before,
                peer,
                topics,
                messages,
                error,
                ..
            } => self.apply_chat_media_loaded(peer, before, topics, messages, error),
            WorkerUpdate::NetworkMetricsLoaded {
                pool,
                ntp_offset_ms,
                ..
            } => {
                self.pool_telemetry = pool;
                if self.ntp_offset_ms.is_none() {
                    self.ntp_offset_ms = ntp_offset_ms;
                }
            }
            WorkerUpdate::NetworkDiagnosticsLoaded {
                pool,
                ntp_offset_ms,
                doctor,
                error,
                ..
            } => {
                self.pool_telemetry = pool;
                if let Some(probed) = doctor.as_ref().and_then(|d| d.ntp.probe_offset_ms) {
                    self.ntp_offset_ms = Some(probed);
                } else if self.ntp_offset_ms.is_none() {
                    self.ntp_offset_ms = ntp_offset_ms;
                }
                if let Some(rep) = doctor {
                    self.doctor_report = Some(*rep);
                }
                self.network_error = error;
            }
            WorkerUpdate::AccountsLoaded {
                accounts,
                namespaces,
                revisions,
                error,
            } => {
                self.account_revisions = revisions;
                self.apply_accounts_loaded(accounts, namespaces, error);
            }
            // Gated on `requested`: a failure for a switch the UI already moved past must not
            // drag it back.
            WorkerUpdate::NamespaceSwitchFailed {
                active_namespace,
                message,
                ..
            } => {
                self.active_namespace = active_namespace;
                self.dialogs_loading = false;
                self.clear_auth_modal();
                self.set_status(true, &message);
            }
            WorkerUpdate::LoggedOut(summary) => {
                if summary.namespace == self.active_namespace {
                    self.live_snapshots.clear();
                    self.clear_active_account_data(false);
                }
                self.set_status(
                    false,
                    &format!(
                        "Logged out ns '{}' (remote={}, local_purged={})",
                        summary.namespace, summary.remote_logged_out, summary.local_purged
                    ),
                );
            }
            WorkerUpdate::LogoutFailed { message, .. } => {
                self.dialogs_loading = false;
                for d in &mut self.dialogs {
                    d.loading = false;
                }
                self.set_status(true, &message);
            }
            WorkerUpdate::StatusBanner {
                is_error, message, ..
            } => {
                self.set_status(is_error, &message);
            }
            WorkerUpdate::UpdateAvailable(offer) => self.offer_update(offer),
            WorkerUpdate::UpdateInstalled { version } => {
                if let Some(update) = self.update.as_mut().filter(|u| u.offer.latest == version) {
                    update.phase = UpdatePhase::Installed;
                    update.dismissed = false;
                }
            }
            WorkerUpdate::UpdateFailed { version, message } => {
                if let Some(update) = self.update.as_mut().filter(|u| u.offer.latest == version) {
                    update.phase = UpdatePhase::Failed(sanitize_single_line(&message));
                    update.dismissed = false;
                }
            }
        }
        self.clamp_active_selection();
    }

    /// Shows the banner for `offer`, unless an install is already underway or done.
    fn offer_update(&mut self, offer: UpdateOffer) {
        let busy = self
            .update
            .as_ref()
            .is_some_and(|u| matches!(u.phase, UpdatePhase::Installing | UpdatePhase::Installed));
        if busy || self.update.as_ref().is_some_and(|u| u.offer == offer) {
            return;
        }
        self.update = Some(UpdateState {
            offer,
            phase: UpdatePhase::Offered,
            dismissed: false,
        });
    }

    /// Dialog refresh: keeps per-chat topics/messages of entries that survive the reload,
    /// moving them out of the previous list instead of cloning.
    fn apply_dialogs_loaded(
        &mut self,
        dialogs: Vec<tdl_protocol::DialogSummary>,
        error: Option<String>,
    ) {
        self.dialogs_loading = false;
        self.dialogs_error = error;
        if !dialogs.is_empty() || self.dialogs_error.is_none() {
            let mut prev_by_peer: HashMap<(PeerIdKind, i64), ChatEntry> = self
                .dialogs
                .drain(..)
                .map(|e| ((e.dialog.peer.kind, e.dialog.peer.id), e))
                .collect();
            self.dialogs = dialogs
                .into_iter()
                .map(|d| {
                    if let Some(mut existing) = prev_by_peer.remove(&(d.peer.kind, d.peer.id)) {
                        existing.dialog = d;
                        existing
                    } else {
                        ChatEntry {
                            dialog: d,
                            topics: Vec::new(),
                            messages: Vec::new(),
                            scanned: 0,
                            next_before: None,
                            loaded: false,
                            loading: false,
                            error: None,
                        }
                    }
                })
                .collect();
        } else if let Some(ref err) = self.dialogs_error {
            let message = format!("Refresh dialogs failed: {err}");
            self.set_status(true, &message);
        }
    }

    /// Merges the engine's authenticated accounts with the stored namespace list, keeping a
    /// synthetic entry for the active namespace even when nothing is stored for it.
    fn apply_accounts_loaded(
        &mut self,
        accounts: Vec<tdl_engine::AccountSummary>,
        namespaces: Vec<tdl_storage::NamespaceRecord>,
        error: Option<String>,
    ) {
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
        merged
            .entry(self.active_namespace.clone())
            .or_insert_with(|| AccountEntry::signed_out(self.active_namespace.clone()));
        self.accounts = merged.into_values().collect();
    }
}

#[cfg(test)]
mod tests;
