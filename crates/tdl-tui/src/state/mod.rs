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
mod tests {
    use tdl_core::TransferKind;
    use tdl_engine::{EngineEvent, QrStepOutcome};
    use tdl_protocol::{DialogSummary, MessageSummary, PeerIdKind, PeerRefData};

    use super::*;
    use crate::config::TuiColorMode;

    #[test]
    fn queue_lists_only_unfinished_tasks() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let tasks = [
            TransferState::Paused,
            TransferState::Failed,
            TransferState::Completed,
            TransferState::Canceled,
        ]
        .map(|state| {
            let mut task = TransferTask::new(
                Namespace::default(),
                TransferKind::Download,
                10,
                1_700_000_000,
            );
            task.state = state;
            task
        });
        app.apply_worker_update(WorkerUpdate::TasksLoaded {
            namespace: Namespace::default(),
            tasks: tasks.to_vec(),
        });
        app.set_view(TuiView::Queue);
        let mut shown: Vec<_> = app.filtered_queue_tasks().iter().map(|t| t.state).collect();
        shown.sort_by_key(|s| format!("{s:?}"));
        assert_eq!(shown, [TransferState::Failed, TransferState::Paused]);
        app.move_selection(10);
        assert_eq!(
            app.queue_selected, 1,
            "selection must clamp to the shown rows"
        );
    }

    #[test]
    fn info_toasts_expire_and_errors_stay() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        for is_error in [false, true] {
            app.status = Some(StatusBanner {
                is_error,
                message: "saved".into(),
            });
            let expired = (0..=TOAST_TICKS).any(|_| app.on_tick());
            assert_eq!(expired, !is_error);
            assert_eq!(app.status.is_none(), !is_error);
        }
    }

    #[test]
    fn state_changes_keep_queue_rows_in_place() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let tasks: Vec<TransferTask> = (0..3)
            .map(|i| {
                let mut task =
                    TransferTask::new(Namespace::default(), TransferKind::Download, 10, 1_000 + i);
                task.state = TransferState::Queued;
                task
            })
            .collect();
        let ids: Vec<_> = tasks.iter().map(|t| t.id).collect();
        app.apply_worker_update(WorkerUpdate::TasksLoaded {
            namespace: Namespace::default(),
            tasks,
        });
        app.set_view(TuiView::Queue);
        app.move_selection(2);
        app.apply_engine_event(EngineEvent::TaskStateChanged {
            task_id: ids[2],
            from: Some(TransferState::Queued),
            to: TransferState::Paused,
            reason: None,
            at_ms: 9_999,
        });
        let order: Vec<_> = app.filtered_queue_tasks().iter().map(|t| t.id).collect();
        assert_eq!(order, ids, "rows stay in creation order");
        assert_eq!(
            app.selected_task_id(),
            Some(ids[2]),
            "cursor stays on the paused task"
        );
    }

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
                },
                DialogSummary {
                    peer: chan_peer.clone(),
                    title: "Channel 2001".to_string(),
                    username: None,
                    is_forum: false,
                    is_broadcast: true,
                    is_megagroup: false,
                    noforwards: false,
                },
            ],
            error: None,
        });

        app.apply_worker_update(WorkerUpdate::ChatMediaLoaded {
            before: 0,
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
            }],
            error: None,
        });

        assert!(!app.dialogs[0].loaded, "User 2001 must remain unloaded");
        assert!(app.dialogs[0].messages.is_empty());
        assert!(app.dialogs[1].loaded, "Channel 2001 must receive messages");
        assert_eq!(app.dialogs[1].scanned, 1);
        assert!(app.dialogs[1].messages.is_empty());
        assert_eq!(app.dialogs[1].dialog.peer, user_peer_or_chan(true));
    }

    #[test]
    fn auth_failed_clears_modal_input_and_sets_single_banner() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let token = tdl_protocol::CodeToken {
            phone: "+1000".to_string(),
            phone_code_hash: "h".to_string(),
        };
        app.auth_modal = Some(AuthModal::PhoneInput {
            phone: "+1000".to_string(),
        });
        let req_id = app.begin_auth_req();
        app.apply_worker_update(WorkerUpdate::AuthCodeSent {
            namespace: Namespace::default(),
            req_id,
            token,
        });
        match &mut app.auth_modal {
            Some(AuthModal::CodeInput { code, .. }) => {
                code.push_str("99999");
            }
            other => panic!("expected CodeInput modal, got {other:?}"),
        }
        let code_req = app.begin_auth_req();
        app.apply_worker_update(WorkerUpdate::AuthFailed {
            namespace: Namespace::default(),
            req_id: code_req,
            message: "Login failed: invalid login code".to_string(),
        });
        match &app.auth_modal {
            Some(AuthModal::CodeInput { code, .. }) => {
                assert!(code.is_empty(), "wrong code must be cleared for retype");
            }
            other => panic!("modal must stay open at CodeInput, got {other:?}"),
        }
        let banner = app.status.as_ref().expect("banner");
        assert!(banner.is_error);
        assert_eq!(banner.message, "Login failed: invalid login code");

        // TdataImport passcode is also cleared on AuthFailed.
        app.auth_modal = Some(AuthModal::TdataImport {
            path: "/tmp/tdata".to_string(),
            passcode: Redacted::new("wrong-pass".to_string()),
            editing_passcode: true,
            inspection: None,
            selected_account: 0,
        });
        let tdata_req = app.begin_auth_req();
        app.apply_worker_update(WorkerUpdate::AuthFailed {
            namespace: Namespace::default(),
            req_id: tdata_req,
            message: "tdata import failed: wrong passcode".to_string(),
        });
        match &app.auth_modal {
            Some(AuthModal::TdataImport { passcode, .. }) => {
                assert!(passcode.is_empty(), "wrong tdata passcode must be cleared");
            }
            other => panic!("expected TdataImport modal, got {other:?}"),
        }

        // Mismatched modal state must still settle auth_req so input is not stuck.
        let mismatched_req = app.begin_auth_req();
        app.apply_worker_update(WorkerUpdate::AuthCodeSent {
            namespace: Namespace::default(),
            req_id: mismatched_req,
            token: tdl_protocol::CodeToken {
                phone: "+1000".to_string(),
                phone_code_hash: "h".to_string(),
            },
        });
        assert!(!app.auth_pending());
    }

    #[test]
    fn vanished_stored_transfer_does_not_leave_an_active_row() {
        use tdl_core::TransferKind;

        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let now = Instant::now();
        let mut external =
            TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
        external.state = TransferState::Running;
        let external_id = external.id;
        let mut local = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
        local.state = TransferState::Running;
        let local_id = local.id;

        app.apply_tasks_loaded_at(vec![external, local], now);
        assert_eq!(app.filtered_active_transfers().len(), 2);
        app.live_snapshots
            .get_mut(&local_id)
            .expect("local snapshot")
            .target_workers = 1;

        app.apply_tasks_loaded_at(Vec::new(), now);
        assert!(!app.live_snapshots.contains_key(&external_id));
        assert_eq!(
            app.filtered_active_transfers()
                .iter()
                .map(|t| t.task_id)
                .collect::<Vec<_>>(),
            vec![local_id]
        );
    }

    #[test]
    fn tasks_loaded_prunes_terminal_live_snapshots_unless_storage_lags_active() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let now = Instant::now();
        let mut lagging =
            TransferTask::new(Namespace::default(), TransferKind::Download, 1024, 100);
        lagging.state = TransferState::Running;
        let lagging_id = lagging.id;

        let mut finished =
            TransferTask::new(Namespace::default(), TransferKind::Download, 1024, 200);
        finished.state = TransferState::Completed;
        let finished_id = finished.id;

        for (id, state) in [
            (lagging_id, TransferState::Completed),
            (finished_id, TransferState::Completed),
        ] {
            app.live_snapshots.insert(
                id,
                TaskProgressSnapshot {
                    state,
                    ..TaskProgressSnapshot::queued(
                        id,
                        Namespace::default(),
                        TransferKind::Download,
                        1024,
                        500,
                    )
                },
            );
        }

        app.apply_tasks_loaded_at(vec![lagging, finished], now);
        assert!(
            app.live_snapshots.contains_key(&lagging_id),
            "terminal snapshot must stay while persisted storage still lags as active"
        );
        assert!(
            !app.live_snapshots.contains_key(&finished_id),
            "terminal snapshot must be pruned once persisted storage agrees it is inactive"
        );
        assert!(
            app.filtered_active_transfers().is_empty(),
            "lagging active row in storage must not resurrect completed task"
        );
    }

    #[test]
    fn external_transfer_rates_use_local_receipt_time_and_leave_engine_stats_untouched() {
        use std::time::Duration;

        use tdl_core::TransferKind;

        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let ns = Namespace::default();
        let total = 40 * 1024 * 1024;
        let ten_mib = 10 * 1024 * 1024;
        let task_id = TransferId::new();
        let mut first = TransferTask::new(ns.clone(), TransferKind::Download, total, 10_000);
        first.id = task_id;
        first.state = TransferState::Running;
        first.bitmap.mark_range_done(0, ten_mib);

        let t0 = Instant::now();
        app.apply_tasks_loaded_at(vec![first.clone()], t0);
        assert_eq!(app.live_snapshots[&task_id].bytes_per_sec, 0);

        let mut second = first.clone();
        second.bitmap.mark_range_done(ten_mib, ten_mib);
        assert_eq!(second.updated_at_ms, first.updated_at_ms);
        app.apply_tasks_loaded_at(vec![second.clone()], t0 + Duration::from_secs(2));

        let snap = &app.live_snapshots[&task_id];
        let expected_bps = 5 * 1024 * 1024;
        assert!(
            snap.bytes_per_sec.abs_diff(expected_bps) <= 1024,
            "bps={} expected≈{}",
            snap.bytes_per_sec,
            expected_bps
        );
        assert_eq!(snap.eta_seconds, Some(4));

        let mut restarted = first;
        restarted.bitmap = tdl_core::ChunkBitmap::new(total);
        app.apply_tasks_loaded_at(vec![restarted.clone()], t0 + Duration::from_secs(3));
        let snap = &app.live_snapshots[&task_id];
        assert_eq!(snap.bytes_done, 0);
        assert_eq!(snap.bytes_per_sec, 0, "reset must clear old rate");
        assert_eq!(snap.eta_seconds, None);

        restarted.bitmap.mark_range_done(0, ten_mib);
        app.apply_tasks_loaded_at(vec![restarted], t0 + Duration::from_secs(4));
        let snap = &app.live_snapshots[&task_id];
        assert_eq!(
            snap.bytes_per_sec, ten_mib,
            "measure from the reset, not the old watermark"
        );
        assert_eq!(snap.eta_seconds, Some(3));

        let mut completed = second;
        completed.state = TransferState::Completed;
        app.apply_tasks_loaded_at(vec![completed], t0 + Duration::from_secs(5));
        assert!(!app.external_transfer_samples.contains_key(&task_id));

        let engine_task_id = TransferId::new();
        let mut engine_task = TransferTask::new(ns, TransferKind::Download, total, 20_000);
        engine_task.id = engine_task_id;
        engine_task.state = TransferState::Running;
        engine_task.bitmap.mark_range_done(0, ten_mib);
        app.live_snapshots.insert(
            engine_task_id,
            TaskProgressSnapshot {
                task_id: engine_task_id,
                namespace: engine_task.namespace.clone(),
                kind: engine_task.kind,
                state: TransferState::Running,
                bytes_done: 111,
                total_bytes: total,
                chunks_done: 7,
                total_chunks: 40,
                bytes_per_sec: 123_456,
                eta_seconds: Some(9),
                active_workers: 4,
                target_workers: 4,
                updated_at_ms: 99_999,
            },
        );
        app.apply_tasks_loaded_at(vec![engine_task], t0 + Duration::from_secs(6));
        let engine_snap = &app.live_snapshots[&engine_task_id];
        assert_eq!(engine_snap.bytes_done, 111);
        assert_eq!(engine_snap.chunks_done, 7);
        assert_eq!(engine_snap.bytes_per_sec, 123_456);
        assert_eq!(engine_snap.eta_seconds, Some(9));
    }

    #[test]
    fn live_snapshots_clear_eta_ignore_stale_paused_polls_and_prune_settled_paused() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let ns = Namespace::default();
        let task_id = TransferId::new();
        let now = Instant::now();

        app.apply_engine_event(EngineEvent::TransferProgress(TaskProgressSnapshot {
            task_id,
            namespace: ns.clone(),
            kind: TransferKind::Download,
            state: TransferState::Running,
            bytes_done: 500,
            total_bytes: 1000,
            chunks_done: 1,
            total_chunks: 2,
            bytes_per_sec: 250,
            eta_seconds: Some(2),
            active_workers: 2,
            target_workers: 4,
            updated_at_ms: 200,
        }));

        // A stale Paused poll (updated_at_ms=100 < 200) must not overwrite live Running state.
        let mut stale_paused = TransferTask::new(ns.clone(), TransferKind::Download, 1000, 100);
        stale_paused.id = task_id;
        stale_paused.state = TransferState::Paused;
        app.apply_tasks_loaded_at(vec![stale_paused], now);
        assert_eq!(app.live_snapshots[&task_id].state, TransferState::Running);

        // Pausing clears rate, ETA, active_workers, and target_workers.
        app.apply_engine_event(EngineEvent::TaskStateChanged {
            task_id,
            from: Some(TransferState::Running),
            to: TransferState::Paused,
            reason: Some("paused".into()),
            at_ms: 300,
        });
        let paused_snap = &app.live_snapshots[&task_id];
        assert_eq!(paused_snap.state, TransferState::Paused);
        assert_eq!(paused_snap.bytes_per_sec, 0);
        assert_eq!(paused_snap.eta_seconds, None);
        assert_eq!(paused_snap.active_workers, 0);
        assert_eq!(paused_snap.target_workers, 0);

        // Once persisted storage agrees the task is Paused, it is pruned from live_snapshots.
        let mut settled_paused = TransferTask::new(ns, TransferKind::Download, 1000, 300);
        settled_paused.id = task_id;
        settled_paused.state = TransferState::Paused;
        app.apply_tasks_loaded_at(
            vec![settled_paused],
            now + std::time::Duration::from_secs(1),
        );
        assert!(
            !app.live_snapshots.contains_key(&task_id),
            "settled paused snapshot must be pruned from live_snapshots"
        );
    }

    #[test]
    fn tdata_inspection_is_invalidated_on_edit_paste_and_auth_failure() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let sample_inspection = || tdl_engine::TdataInspection {
            tdata_dir: std::path::PathBuf::from("/tmp/tdata"),
            accounts: vec![tdl_engine::TdataAccountSummary {
                index: 0,
                user_id: 42,
                main_dc: 2,
                file_key: "key".into(),
            }],
        };

        app.auth_modal = Some(AuthModal::TdataImport {
            path: "/tmp/tdata".into(),
            passcode: Redacted::new(String::new()),
            editing_passcode: false,
            inspection: Some(sample_inspection()),
            selected_account: 1,
        });
        assert!(app.handle_paste("/sub"));
        let Some(AuthModal::TdataImport {
            inspection,
            selected_account,
            ..
        }) = &app.auth_modal
        else {
            panic!("expected TdataImport modal");
        };
        assert!(inspection.is_none(), "paste must clear stale inspection");
        assert_eq!(*selected_account, 0);

        // Re-populate and verify AuthFailed also clears inspection and zeroizes passcode.
        let req_id = app.begin_auth_req();
        app.auth_modal = Some(AuthModal::TdataImport {
            path: "/tmp/tdata".into(),
            passcode: Redacted::new("secret".into()),
            editing_passcode: true,
            inspection: Some(sample_inspection()),
            selected_account: 1,
        });
        app.apply_worker_update(WorkerUpdate::AuthFailed {
            namespace: Namespace::default(),
            req_id,
            message: "wrong passcode".into(),
        });
        let Some(AuthModal::TdataImport {
            passcode,
            inspection,
            selected_account,
            ..
        }) = &app.auth_modal
        else {
            panic!("expected TdataImport modal");
        };
        assert!(passcode.is_empty());
        assert!(inspection.is_none());
        assert_eq!(*selected_account, 0);
    }

    #[test]
    fn a_failed_earlier_switch_does_not_revert_a_later_one() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let first = app.active_namespace.clone();
        let b = Namespace::new("b").expect("namespace");
        let c = Namespace::new("c").expect("namespace");
        app.switch_namespace(b.clone());
        app.switch_namespace(c.clone());

        // The worker stays on the first account after building `b` fails, then moves to `c`.
        app.apply_worker_update(WorkerUpdate::NamespaceSwitchFailed {
            requested: b.clone(),
            active_namespace: first.clone(),
            message: "Failed to switch engine to 'b': unreachable".to_string(),
        });
        assert_eq!(
            app.active_namespace, c,
            "a stale failure must not undo the switch to c"
        );
        app.apply_worker_update(WorkerUpdate::HistoryLoaded {
            namespace: c.clone(),
            history: Vec::new(),
        });
        assert!(
            app.switching_from.is_none(),
            "c's own data confirms the switch"
        );

        // A failure for the account the UI is waiting on still falls back.
        app.switch_namespace(b.clone());
        app.apply_worker_update(WorkerUpdate::NamespaceSwitchFailed {
            requested: b,
            active_namespace: c.clone(),
            message: "Failed to switch engine to 'b': unreachable".to_string(),
        });
        assert_eq!(app.active_namespace, c);
        assert!(app.status.as_ref().is_some_and(|s| s.is_error));
    }

    #[test]
    fn the_engine_being_replaced_cannot_reach_the_new_account() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.switch_namespace(Namespace::new("b").expect("namespace"));
        let banner = app.status.clone();
        app.apply_engine_event(EngineEvent::LogNotice {
            level: tdl_engine::NoticeLevel::Info,
            task_id: None,
            message: "notice from the previous account".to_string(),
        });
        app.apply_engine_event(EngineEvent::Error {
            task_id: None,
            message: "error from the previous account".to_string(),
            retryable: false,
        });
        app.apply_engine_event(EngineEvent::TaskStateChanged {
            task_id: TransferId::new(),
            from: Some(TransferState::Running),
            to: TransferState::Completed,
            reason: None,
            at_ms: 1,
        });
        assert_eq!(app.status, banner);
        assert!(
            !app.fx_completed,
            "another account's finished task must not set off fireworks"
        );
    }

    #[test]
    fn list_filters_match_the_state_words_on_screen() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.history.push(TransferHistoryEntry {
            id: 1,
            task_id: TransferId::new(),
            namespace: Namespace::default(),
            kind: TransferKind::Download,
            final_state: TransferState::Completed,
            destination: Some(std::path::PathBuf::from("photo.jpg")),
            total_bytes: 10,
            duration_ms: 1_000,
            completed_at_ms: 1_700_000_000,
            error_summary: None,
        });
        let mut waiting = TransferTask::new(
            Namespace::default(),
            TransferKind::Download,
            10,
            1_700_000_000,
        );
        waiting.state = TransferState::WaitingRateLimit;
        app.apply_worker_update(WorkerUpdate::TasksLoaded {
            namespace: Namespace::default(),
            tasks: vec![waiting],
        });

        app.filter_query = "done".to_string();
        assert_eq!(app.filtered_history().len(), 1, "History shows `done`");
        app.filter_query = "rate limited".to_string();
        assert_eq!(app.filtered_queue_tasks().len(), 1);
        assert_eq!(app.filtered_active_transfers().len(), 1);
        app.filter_query = "completed".to_string();
        assert!(
            app.filtered_history().is_empty(),
            "internal names stay hidden"
        );
    }

    #[test]
    fn tasks_without_a_name_show_the_same_label_in_every_view() {
        for kind in [
            TransferKind::Download,
            TransferKind::Upload,
            TransferKind::Forward,
        ] {
            let task = TransferTask::new(Namespace::default(), kind, 10, 1_700_000_000);
            assert_eq!(
                task_name(&task),
                format!("task-{}", &task.id.to_string()[..8]),
                "{kind:?}"
            );
        }
    }

    /// One update of each namespaced kind, tagged with `ns`. `AuthPasswordRequired` is left
    /// out: its 2FA challenge can only be built by the engine.
    fn namespaced_updates(ns: &Namespace) -> Vec<WorkerUpdate> {
        let namespace = || ns.clone();
        vec![
            WorkerUpdate::TasksLoaded {
                namespace: namespace(),
                tasks: vec![TransferTask::new(
                    ns.clone(),
                    TransferKind::Download,
                    10,
                    1_700_000_000,
                )],
            },
            WorkerUpdate::HistoryLoaded {
                namespace: namespace(),
                history: Vec::new(),
            },
            WorkerUpdate::DialogsLoaded {
                namespace: namespace(),
                dialogs: Vec::new(),
                error: Some("dialogs down".to_string()),
            },
            WorkerUpdate::ChatMediaLoaded {
                before: 0,
                namespace: namespace(),
                peer: user_peer_or_chan(false),
                topics: Vec::new(),
                messages: Vec::new(),
                error: None,
            },
            WorkerUpdate::NetworkMetricsLoaded {
                namespace: namespace(),
                pool: DcPoolTelemetry::default(),
                ntp_offset_ms: Some(5),
            },
            WorkerUpdate::NetworkDiagnosticsLoaded {
                namespace: namespace(),
                pool: DcPoolTelemetry::default(),
                ntp_offset_ms: Some(5),
                doctor: None,
                error: Some("probe failed".to_string()),
            },
            WorkerUpdate::AuthFailed {
                namespace: namespace(),
                req_id: 1,
                message: "bad code".to_string(),
            },
            WorkerUpdate::AuthCodeSent {
                namespace: namespace(),
                req_id: 1,
                token: tdl_protocol::CodeToken {
                    phone: "+1000".to_string(),
                    phone_code_hash: "h".to_string(),
                },
            },
            WorkerUpdate::AuthQrStep {
                namespace: namespace(),
                req_id: 1,
                step: QrStepOutcome::Token {
                    login_url: zeroize::Zeroizing::new("tg://login?token=AQ".to_string()),
                    expires_unix: 1,
                },
            },
            WorkerUpdate::NamespaceSwitchFailed {
                requested: namespace(),
                active_namespace: Namespace::new("fallback").expect("namespace"),
                message: "switch failed".to_string(),
            },
        ]
    }

    /// An app mid-switch with a phone dialog waiting, so every namespaced update that is
    /// applied leaves a visible trace.
    fn app_awaiting_switch_and_code() -> TuiApp {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.switching_from = Some(Namespace::new("previous").expect("namespace"));
        app.auth_modal = Some(AuthModal::PhoneInput {
            phone: "+1000".to_string(),
        });
        let _ = app.begin_auth_req();
        app
    }

    #[test]
    fn updates_for_another_account_change_nothing() {
        let other = Namespace::new("other").expect("namespace");
        let mut stale = namespaced_updates(&other);
        stale.push(WorkerUpdate::EngineEvent(Box::new(
            EngineEvent::TaskAdded {
                task_id: TransferId::new(),
                namespace: other.clone(),
                kind: TransferKind::Download,
                total_bytes: 10,
                destination: None,
            },
        )));
        for upd in stale {
            let mut app = app_awaiting_switch_and_code();
            let before = format!("{app:?}");
            let label = format!("{upd:?}");
            app.apply_worker_update(upd);
            assert_eq!(format!("{app:?}"), before, "{label}");
        }
    }

    #[test]
    fn updates_for_the_active_account_confirm_a_pending_switch() {
        for upd in namespaced_updates(&Namespace::default()) {
            let mut app = app_awaiting_switch_and_code();
            let label = format!("{upd:?}");
            app.apply_worker_update(upd);
            assert!(app.switching_from.is_none(), "{label}");
        }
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

    #[test]
    fn tdata_inspect_and_qr_progress_clear_stale_auth_error_banner() {
        let ns = Namespace::default();

        // TdataInspected clears a stale error from a previous failed inspect/import attempt.
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.auth_modal = Some(AuthModal::TdataImport {
            path: "/tmp/tdata".to_string(),
            passcode: Redacted::new(String::new()),
            editing_passcode: false,
            inspection: None,
            selected_account: 0,
        });
        let req1 = app.begin_auth_req();
        app.apply_worker_update(WorkerUpdate::AuthFailed {
            namespace: ns.clone(),
            req_id: req1,
            message: "tdata inspect failed: wrong passcode".to_string(),
        });
        assert!(app.status.as_ref().is_some_and(|s| s.is_error));
        let req2 = app.begin_auth_req();
        app.apply_worker_update(WorkerUpdate::TdataInspected {
            namespace: ns.clone(),
            req_id: req2,
            inspection: tdl_engine::TdataInspection {
                tdata_dir: std::path::PathBuf::from("/tmp/tdata"),
                accounts: Vec::new(),
            },
        });
        assert!(app.status.is_none());

        // QrStepOutcome::Token clears a stale error from a prior QR poll failure.
        app.auth_modal = Some(AuthModal::QrLogin {
            login_url: Redacted::new(String::new()),
            expires_unix: 0,
            status: "Starting".to_string(),
        });
        let qr1 = app.begin_auth_req();
        app.apply_worker_update(WorkerUpdate::AuthFailed {
            namespace: ns.clone(),
            req_id: qr1,
            message: "QR poll failed: transient".to_string(),
        });
        assert!(app.status.as_ref().is_some_and(|s| s.is_error));
        let qr2 = app.begin_auth_req();
        app.apply_worker_update(WorkerUpdate::AuthQrStep {
            namespace: ns,
            req_id: qr2,
            step: QrStepOutcome::Token {
                login_url: zeroize::Zeroizing::new("tg://login?token=AQ".to_string()),
                expires_unix: 123,
            },
        });
        assert!(app.status.is_none());
    }

    #[test]
    fn network_metrics_poll_preserves_probed_ntp_offset_from_diagnostics() {
        let ns = Namespace::default();
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        // Initial backfill from startup engine offset works when no offset is cached yet.
        app.apply_worker_update(WorkerUpdate::NetworkMetricsLoaded {
            namespace: ns.clone(),
            pool: tdl_engine::DcPoolTelemetry::default(),
            ntp_offset_ms: Some(150),
        });
        assert_eq!(app.ntp_offset_ms, Some(150));

        // A freshly probed diagnostics report updates the displayed offset.
        let doctor = Box::new(tdl_engine::DoctorReport {
            version: "0.1.6".to_string(),
            healthy: true,
            config: tdl_engine::RedactedConfigReport {
                namespace: "default".to_string(),
                data_dir: std::path::PathBuf::from("/tmp/tdln"),
                storage_kind: "sqlite".to_string(),
                app_kind: "builtin".to_string(),
                api_id: 1,
                threads: 4,
                limit: 2,
                pool_size: 4,
                part_size: 524_288,
                reconnect_timeout_ms: None,
                proxy: tdl_engine::RedactedProxyReport {
                    kind: "direct".to_string(),
                    host: None,
                    port: None,
                    has_auth: false,
                    tls: false,
                    tls_verify: true,
                    custom_ca_configured: false,
                    custom_ca_readable: None,
                },
                ntp_server: Some("pool.ntp.org".to_string()),
                mtproto_endpoint: None,
                update_base_url: None,
            },
            storage: tdl_engine::StorageDiagnostics {
                db_path: std::path::PathBuf::from("/tmp/tdln/tdln.sqlite"),
                db_strict_perms_ok: true,
                db_perm_error: None,
                integrity_check: "ok".to_string(),
                journal_mode: "wal".to_string(),
                schema_version: 1,
                pending_overlay_bitmaps: 0,
                total_writes: 0,
                wal_checkpoint_count: 0,
                namespaces_count: 1,
            },
            secrets: tdl_engine::SecretDiagnostics {
                active_backend: "file".to_string(),
                keyring_probe_ok: false,
                fallback_reason: None,
                stored_accounts_count: 1,
                store_error: None,
            },
            pool: tdl_engine::DcPoolTelemetry::default(),
            ntp: tdl_engine::NtpDiagnostics {
                configured_server: Some("pool.ntp.org".to_string()),
                cached_offset_ms: None,
                probe_server: Some("pool.ntp.org".to_string()),
                probe_offset_ms: Some(-42),
                probe_error: None,
            },
            connectivity: tdl_engine::ConnectivityDiagnostics {
                home_dc: 2,
                primary_dc_count: 1,
                media_only_dc_count: 0,
                cdn_dc_count: 0,
                dc_options_ok: true,
                dc_options_error: None,
            },
        });
        app.apply_worker_update(WorkerUpdate::NetworkDiagnosticsLoaded {
            namespace: ns.clone(),
            pool: tdl_engine::DcPoolTelemetry::default(),
            ntp_offset_ms: Some(-42),
            doctor: Some(doctor.clone()),
            error: None,
        });
        assert_eq!(app.ntp_offset_ms, Some(-42));

        // Periodic metrics polls (both None and stale startup Some(150)) and failed diagnostics
        // probes must NOT overwrite the freshly probed offset.
        for stale in [None, Some(150)] {
            app.apply_worker_update(WorkerUpdate::NetworkMetricsLoaded {
                namespace: ns.clone(),
                pool: tdl_engine::DcPoolTelemetry::default(),
                ntp_offset_ms: stale,
            });
            assert_eq!(app.ntp_offset_ms, Some(-42));
        }
        app.apply_worker_update(WorkerUpdate::NetworkDiagnosticsLoaded {
            namespace: ns.clone(),
            pool: tdl_engine::DcPoolTelemetry::default(),
            ntp_offset_ms: Some(150),
            doctor: None,
            error: Some("probe failed".to_string()),
        });
        assert_eq!(app.ntp_offset_ms, Some(-42));

        // A diagnostics report whose SNTP probe errored (probe_offset_ms = None) must also
        // preserve the previously probed offset instead of reverting to None or stale startup data.
        let mut failed_probe_doctor = doctor.clone();
        failed_probe_doctor.ntp.probe_offset_ms = None;
        failed_probe_doctor.ntp.probe_error = Some("sntp timeout".to_string());
        for fallback in [None, Some(150)] {
            app.apply_worker_update(WorkerUpdate::NetworkDiagnosticsLoaded {
                namespace: ns.clone(),
                pool: tdl_engine::DcPoolTelemetry::default(),
                ntp_offset_ms: fallback,
                doctor: Some(failed_probe_doctor.clone()),
                error: None,
            });
            assert_eq!(app.ntp_offset_ms, Some(-42));
        }

        // A later successful diagnostics probe updates the offset again.
        let mut next_doctor = doctor;
        next_doctor.ntp.probe_offset_ms = Some(15);
        app.apply_worker_update(WorkerUpdate::NetworkDiagnosticsLoaded {
            namespace: ns,
            pool: tdl_engine::DcPoolTelemetry::default(),
            ntp_offset_ms: Some(15),
            doctor: Some(next_doctor),
            error: None,
        });
        assert_eq!(app.ntp_offset_ms, Some(15));
    }

    #[test]
    fn logout_failed_and_tdata_imported_clear_quiesced_loading_flags() {
        let ns = Namespace::default();
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        app.dialogs_loading = true;
        app.dialogs.push(ChatEntry {
            dialog: tdl_protocol::DialogSummary {
                peer: tdl_protocol::PeerRefData {
                    kind: tdl_protocol::PeerIdKind::Channel,
                    id: 7,
                    access_hash: None,
                },
                title: "Channel".to_string(),
                username: None,
                is_forum: false,
                is_broadcast: true,
                is_megagroup: false,
                noforwards: false,
            },
            topics: Vec::new(),
            messages: Vec::new(),
            scanned: 0,
            next_before: None,
            loaded: false,
            loading: true,
            error: None,
        });

        app.apply_worker_update(WorkerUpdate::LogoutFailed {
            namespace: ns.clone(),
            message: "Logout failed: not found".to_string(),
        });
        assert!(!app.dialogs_loading);
        assert!(!app.dialogs[0].loading);
        assert!(app.status.as_ref().is_some_and(|s| s.is_error));

        // Re-mark chat loading, then deliver TdataImported and verify loading is cleared.
        app.dialogs[0].loading = true;
        app.auth_req = Some(1);
        app.apply_worker_update(WorkerUpdate::TdataImported {
            req_id: 1,
            outcome: tdl_engine::TdataImportOutcome {
                tdata_dir: std::path::PathBuf::from("/tmp/tdata"),
                account_index: 0,
                file_key: "key".to_string(),
                desktop_logged_out: false,
                session: tdl_engine::AuthSessionInfo {
                    namespace: ns,
                    user_id: 1,
                    username: None,
                    first_name: None,
                    last_name: None,
                    is_bot: false,
                    home_dc: 2,
                },
            },
        });
        assert!(!app.dialogs[0].loading);
    }

    #[test]
    fn lag_recovery_removes_evicted_local_work_but_preserves_other_processes() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let namespace = Namespace::default();
        let mut local = TransferTask::new(namespace.clone(), TransferKind::Download, 4096, 1);
        local.state = TransferState::Running;
        let mut external = local.clone();
        external.id = TransferId::new();
        app.apply_tasks_loaded_at(vec![local.clone(), external.clone()], Instant::now());
        let mut running = TaskProgressSnapshot {
            state: TransferState::Running,
            target_workers: 2,
            bytes_per_sec: 1000,
            ..TaskProgressSnapshot::queued(
                local.id,
                namespace.clone(),
                TransferKind::Download,
                4096,
                2,
            )
        };
        app.apply_engine_event(EngineEvent::TransferProgress(running.clone()));
        let snapshot = Box::new(tdl_engine::EngineSnapshot {
            tasks: Vec::new(),
            pool: DcPoolTelemetry::default(),
        });
        // An ordinary refresh may have been taken before the progress event.
        app.apply_worker_update(WorkerUpdate::EngineSnapshot(snapshot.clone()));
        assert_eq!(app.total_speed(), 1000);
        app.apply_worker_update(WorkerUpdate::ProgressResync {
            namespace,
            snapshot,
        });
        assert_eq!(app.total_speed(), 0);
        let rows = app.filtered_active_transfers();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].task_id, external.id);
        running.task_id = TransferId::new();
        app.apply_engine_event(EngineEvent::TransferProgress(running));
        app.apply_tasks_loaded_at(vec![external], Instant::now());
        assert_eq!(app.filtered_active_transfers().len(), 2);
        assert_eq!(app.total_speed(), 1000);
        assert!(!app.live_snapshots.contains_key(&local.id));
    }

    #[test]
    fn engine_snapshot_normalizes_non_running_tasks_ignores_stale_and_unblocks_external_resume() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let ns = Namespace::default();
        let id_wait = TransferId::new();
        let id_ext = TransferId::new();

        // 1. WaitingRateLimit snapshot with stale speed/ETA/workers is normalized and excluded from total_speed.
        app.apply_worker_update(WorkerUpdate::EngineSnapshot(Box::new(
            tdl_engine::EngineSnapshot {
                tasks: vec![TaskProgressSnapshot {
                    task_id: id_wait,
                    namespace: ns.clone(),
                    kind: TransferKind::Download,
                    state: TransferState::WaitingRateLimit,
                    bytes_done: 512,
                    total_bytes: 4096,
                    chunks_done: 1,
                    total_chunks: 8,
                    bytes_per_sec: 900_000,
                    eta_seconds: Some(10),
                    active_workers: 4,
                    target_workers: 4,
                    updated_at_ms: 1_000,
                }],
                pool: DcPoolTelemetry::default(),
            },
        )));
        let wait_snap = app.live_snapshots.get(&id_wait).expect("wait snapshot");
        assert_eq!(wait_snap.bytes_per_sec, 0);
        assert_eq!(wait_snap.eta_seconds, None);
        assert_eq!(wait_snap.active_workers, 0);
        assert_eq!(app.total_speed(), 0);

        // Older out-of-order EngineSnapshot must not overwrite newer state.
        app.apply_engine_event(EngineEvent::TaskStateChanged {
            task_id: id_wait,
            from: Some(TransferState::WaitingRateLimit),
            to: TransferState::Running,
            reason: None,
            at_ms: 2_000,
        });
        app.apply_worker_update(WorkerUpdate::EngineSnapshot(Box::new(
            tdl_engine::EngineSnapshot {
                tasks: vec![TaskProgressSnapshot {
                    task_id: id_wait,
                    namespace: ns.clone(),
                    kind: TransferKind::Download,
                    state: TransferState::Paused,
                    bytes_done: 512,
                    total_bytes: 4096,
                    chunks_done: 1,
                    total_chunks: 8,
                    bytes_per_sec: 0,
                    eta_seconds: None,
                    active_workers: 0,
                    target_workers: 0,
                    updated_at_ms: 1_500,
                }],
                pool: DcPoolTelemetry::default(),
            },
        )));
        assert_eq!(
            app.live_snapshots.get(&id_wait).map(|s| s.state),
            Some(TransferState::Running)
        );

        // 2. Stale Paused engine cache entry (t=1000, workers>0) does not freeze an externally
        //    resumed Running task persisted in SQLite at t=2000.
        let mut ext_task = TransferTask::new(ns.clone(), TransferKind::Download, 4096, 1_000);
        ext_task.id = id_ext;
        ext_task.state = TransferState::Running;
        ext_task.updated_at_ms = 2_000;
        ext_task.bitmap.mark_range_done(0, 1024);
        let t0 = Instant::now();
        app.apply_tasks_loaded_at(vec![ext_task.clone()], t0);

        app.apply_worker_update(WorkerUpdate::EngineSnapshot(Box::new(
            tdl_engine::EngineSnapshot {
                tasks: vec![TaskProgressSnapshot {
                    task_id: id_ext,
                    namespace: ns,
                    kind: TransferKind::Download,
                    state: TransferState::Paused,
                    bytes_done: 512,
                    total_bytes: 4096,
                    chunks_done: 1,
                    total_chunks: 8,
                    bytes_per_sec: 50_000,
                    eta_seconds: Some(5),
                    active_workers: 2,
                    target_workers: 4,
                    updated_at_ms: 1_000,
                }],
                pool: DcPoolTelemetry::default(),
            },
        )));

        ext_task.bitmap.mark_range_done(1024, 1024);
        ext_task.updated_at_ms = 3_000;
        app.apply_tasks_loaded_at(vec![ext_task], t0 + std::time::Duration::from_secs(1));
        let ext_snap = app.live_snapshots.get(&id_ext).expect("ext snapshot");
        assert_eq!(ext_snap.state, TransferState::Running);
        assert_eq!(ext_snap.bytes_done, 2048);
        assert!(ext_snap.bytes_per_sec > 0);

        // 3. Stale broadcast TransferProgress and TaskStateChanged must not regress newer state,
        //    and trailing TransferProgress(Completed) after persisted completion does not re-arm fx.
        app.apply_engine_event(EngineEvent::TransferProgress(TaskProgressSnapshot {
            task_id: id_ext,
            namespace: Namespace::default(),
            kind: TransferKind::Download,
            state: TransferState::Paused,
            bytes_done: 512,
            total_bytes: 4096,
            chunks_done: 1,
            total_chunks: 8,
            bytes_per_sec: 0,
            eta_seconds: None,
            active_workers: 0,
            target_workers: 0,
            updated_at_ms: 2_500,
        }));
        app.apply_engine_event(EngineEvent::TaskStateChanged {
            task_id: id_ext,
            from: Some(TransferState::Running),
            to: TransferState::Failed,
            reason: Some("stale".to_string()),
            at_ms: 2_600,
        });
        assert_eq!(app.live_snapshots[&id_ext].state, TransferState::Running);
        assert_eq!(app.persisted_tasks[&id_ext].state, TransferState::Running);

        let id_done = TransferId::new();
        let mut done_task =
            TransferTask::new(Namespace::default(), TransferKind::Download, 1024, 1_000);
        done_task.id = id_done;
        done_task.state = TransferState::Completed;
        done_task.updated_at_ms = 5_000;
        app.apply_tasks_loaded_at(vec![done_task], t0 + std::time::Duration::from_secs(2));
        app.fx_completed = false;
        app.apply_engine_event(EngineEvent::TransferProgress(TaskProgressSnapshot {
            task_id: id_done,
            namespace: Namespace::default(),
            kind: TransferKind::Download,
            state: TransferState::Completed,
            bytes_done: 1024,
            total_bytes: 1024,
            chunks_done: 1,
            total_chunks: 1,
            bytes_per_sec: 0,
            eta_seconds: None,
            active_workers: 0,
            target_workers: 0,
            updated_at_ms: 5_000,
        }));
        assert!(
            !app.fx_completed,
            "trailing Completed progress for already-persisted Completed task must not re-arm fx"
        );
        assert!(
            !app.live_snapshots.contains_key(&id_done),
            "trailing Completed progress for already-settled task must not re-insert live_snapshot"
        );

        // 4. Same-ms Running TransferProgress must not regress Completed or Paused,
        //    and stale TasksLoaded poll must neither regress persisted_tasks nor rewind live bytes.
        app.apply_engine_event(EngineEvent::TransferProgress(TaskProgressSnapshot {
            task_id: id_done,
            namespace: Namespace::default(),
            kind: TransferKind::Download,
            state: TransferState::Running,
            bytes_done: 512,
            total_bytes: 1024,
            chunks_done: 1,
            total_chunks: 2,
            bytes_per_sec: 512,
            eta_seconds: Some(1),
            active_workers: 1,
            target_workers: 1,
            updated_at_ms: 5_000,
        }));
        assert_eq!(
            app.persisted_tasks[&id_done].state,
            TransferState::Completed
        );

        let id_paused = TransferId::new();
        app.apply_engine_event(EngineEvent::TransferProgress(TaskProgressSnapshot {
            task_id: id_paused,
            namespace: Namespace::default(),
            kind: TransferKind::Download,
            state: TransferState::Running,
            bytes_done: 500,
            total_bytes: 1000,
            chunks_done: 1,
            total_chunks: 2,
            bytes_per_sec: 100,
            eta_seconds: Some(5),
            active_workers: 1,
            target_workers: 2,
            updated_at_ms: 6_000,
        }));
        app.apply_engine_event(EngineEvent::TaskStateChanged {
            task_id: id_paused,
            from: Some(TransferState::Running),
            to: TransferState::Paused,
            reason: None,
            at_ms: 6_000,
        });
        // Same-ms TransferProgress(Running) must not undo Paused.
        app.apply_engine_event(EngineEvent::TransferProgress(TaskProgressSnapshot {
            task_id: id_paused,
            namespace: Namespace::default(),
            kind: TransferKind::Download,
            state: TransferState::Running,
            bytes_done: 500,
            total_bytes: 1000,
            chunks_done: 1,
            total_chunks: 2,
            bytes_per_sec: 100,
            eta_seconds: Some(5),
            active_workers: 1,
            target_workers: 2,
            updated_at_ms: 6_000,
        }));
        assert_eq!(app.live_snapshots[&id_paused].state, TransferState::Paused);

        // Lagging SQLite poll (Running@5500, 100 bytes) must not rewind bytes or clobber persisted_tasks.
        let mut stale_row =
            TransferTask::new(Namespace::default(), TransferKind::Download, 1000, 5_500);
        stale_row.id = id_paused;
        stale_row.state = TransferState::Running;
        stale_row.bitmap.mark_range_done(0, 100);
        app.apply_tasks_loaded_at(vec![stale_row], t0 + std::time::Duration::from_secs(3));
        assert_eq!(app.live_snapshots[&id_paused].state, TransferState::Paused);
        assert_eq!(app.live_snapshots[&id_paused].bytes_done, 500);
        assert_eq!(app.persisted_tasks[&id_paused].state, TransferState::Paused);
    }

    #[test]
    fn stale_storage_poll_keeps_settled_queue_details_and_rate_baseline() {
        let mut app = TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Mono),
        );
        let now = Instant::now();
        let mut old = TransferTask::new(Namespace::default(), TransferKind::Download, 1000, 100);
        old.state = TransferState::Running;
        old.bitmap.mark_range_done(0, 100);
        let id = old.id;
        let mut newer = old.clone();
        newer.bitmap.mark_range_done(100, 400);
        newer.updated_at_ms = 200;
        app.apply_tasks_loaded_at(vec![newer.clone()], now);
        app.apply_tasks_loaded_at(vec![old.clone()], now + std::time::Duration::from_secs(1));
        assert_eq!(app.external_transfer_samples[&id], (500, now));
        newer.state = TransferState::Failed;
        newer.last_error = Some("write failed".into());
        newer.updated_at_ms = 300;
        app.apply_tasks_loaded_at(vec![newer], now + std::time::Duration::from_secs(2));
        app.apply_tasks_loaded_at(vec![old], now + std::time::Duration::from_secs(3));
        let row = &app.persisted_tasks[&id];
        assert_eq!(app.task_progress(row), (500, 1000));
        assert_eq!(row.last_error.as_deref(), Some("write failed"));
    }
}
