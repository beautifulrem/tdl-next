mod auth;
mod media;
mod selection;
mod transfers;
mod types;
mod views;
pub use views::{AccountState, AuthState, ChatState, NetworkState, TransferListState};

use std::collections::HashMap;
use std::time::Instant;
use tdl_core::{Namespace, TransferState};
use tdl_protocol::PeerIdKind;

use crate::config::{TuiConfig, TuiView};
use crate::text::sanitize_single_line;
use crate::theme::TuiTheme;

pub use types::{
    AccountEntry, AuthModal, ChatEntry, ChatsPaneFocus, RateLimitRecord, Redacted, RenderHitboxes,
    SignInIntent, StatusBanner, UiCommand, UpdateOffer, UpdatePhase, UpdateState, WorkerUpdate,
};
pub(crate) use types::{
    PendingSignIn, PendingSignInWait, message_media_name, task_label, task_name,
};

/// Throughput samples kept for the Network chart, one per tick: enough to fill a wide
/// terminal at two samples per cell.
const MAX_THROUGHPUT_SAMPLES: usize = 600;
/// Info toasts stay for about five seconds at the default 100 ms tick; errors stay until replaced.
const TOAST_TICKS: u64 = 50;
/// Maximum number of rate-limit events retained in diagnostics history.
const MAX_RATE_LIMIT_EVENTS: usize = 50;
/// Prefix used for dialog-refresh failure status banners so recovery clears only them.
const DIALOG_REFRESH_ERROR_PREFIX: &str = "Refresh dialogs failed: ";

/// Synchronous state machine and view-model for the fullscreen TUI.
#[derive(Debug)]
pub struct TuiApp {
    pub config: TuiConfig,
    pub theme: TuiTheme,
    pub active_view: TuiView,
    pub active_namespace: Namespace,

    // Overlay & filter state
    pub show_help: bool,
    pub filter_active: bool,
    pub filter_query: String,
    pub status: Option<StatusBanner>,
    /// A newer release on offer; it outlives account switches.
    pub update: Option<UpdateState>,
    /// Keep the original offer for a retry until the preference is on disk.
    pub(crate) pending_skip: Option<UpdateState>,
    /// The update dialog is open.
    pub show_update: bool,
    /// The info toast on screen and the tick it appeared on.
    toast: Option<(String, u64)>,
    pub auth: AuthState,
    pub transfers: TransferListState,
    pub chats: ChatState,
    pub network: NetworkState,
    pub accounts: AccountState,

    // Hitboxes recorded by `render()`
    pub hitboxes: RenderHitboxes,

    /// Ticks since start; drives spinners.
    pub ticks: u64,
    pub(crate) fx: crate::fx::Fx,
    pub(crate) fx_regions: crate::fx::Regions,
    /// The last status message an effect has seen, to spot new toasts.
    fx_toast_seen: Option<String>,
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
            status: None,
            update: None,
            pending_skip: None,
            show_update: false,
            toast: None,
            auth: AuthState::default(),
            chats: ChatState::default(),
            transfers: TransferListState {
                show_detail: true,
                ..TransferListState::default()
            },
            accounts: AccountState {
                entries: vec![initial_account],
                ..AccountState::default()
            },
            network: NetworkState::new(),
            ticks: 0,
            fx: crate::fx::Fx::default(),
            fx_regions: crate::fx::Regions::default(),
            fx_toast_seen: None,
            hitboxes: RenderHitboxes::default(),
        }
    }

    /// Switches to `view`, dropping the previous view's list filter, and clamps selection indices.
    pub fn set_view(&mut self, view: TuiView) -> Option<UiCommand> {
        if view != self.active_view {
            self.auth.pending_sign_in = None;
            self.chats.media_goal = None;
            self.chats.media_index = None;
            self.filter_active = false;
            self.filter_query.clear();
            self.chats.media_filter_query.clear();
            self.fx.view_changed();
        }
        self.active_view = view;
        self.clamp_active_selection();
        match view {
            TuiView::Chats if self.chats.dialogs.is_empty() && !self.chats.dialogs_loading => {
                self.chats.dialogs_loading = true;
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
        self.clear_auth_modal();
        self.clear_account_views(loading_dialogs);
    }

    fn clear_account_views(&mut self, loading_dialogs: bool) {
        let ns = &self.active_namespace;
        self.transfers
            .live_snapshots
            .retain(|_, s| &s.namespace == ns);
        self.transfers = TransferListState {
            live_snapshots: std::mem::take(&mut self.transfers.live_snapshots),
            show_detail: self.transfers.show_detail,
            ..TransferListState::default()
        };
        self.chats = ChatState {
            dialogs_loading: loading_dialogs,
            ..ChatState::default()
        };
        self.network = NetworkState::new();
        self.accounts.error = None;
    }

    /// Switches the active account namespace, purging cached per-account UI state
    /// (`dialogs` with their messages, `history`, `persisted_tasks`, modals) so private data
    /// from the previous namespace never leaks across accounts.
    pub fn switch_namespace(&mut self, ns: Namespace) -> UiCommand {
        self.begin_switch(&ns);
        UiCommand::SwitchNamespace(ns)
    }

    pub(crate) fn begin_switch(&mut self, ns: &Namespace) {
        let previous = std::mem::replace(&mut self.active_namespace, ns.clone());
        // A switch made while another is pending keeps the namespace the worker still runs.
        self.accounts.switching_from.get_or_insert(previous);
        self.clear_active_account_data(true);
        self.set_status(false, &format!("Switched active namespace to '{ns}'"));
        self.clamp_active_selection();
    }

    pub(crate) fn command_not_sent(&mut self, command: UiCommand, worker_closed: bool) {
        let error = if worker_closed {
            "Worker disconnected; restart the TUI to retry"
        } else {
            "Worker queue busy; please retry action"
        };
        match command {
            UiCommand::SkipUpdate { version } => return self.finish_skip(&version, Err(error)),
            UiCommand::SwitchNamespace(_) | UiCommand::OpenForSignIn(_) => {
                self.namespace_switch_not_sent();
                if !worker_closed {
                    return;
                }
            }
            UiCommand::Logout(_)
            | UiCommand::LogoutSession { .. }
            | UiCommand::ClearProfile { .. } => {
                self.auth.pending_sign_in = None;
            }
            UiCommand::LoadDialogs => self.chats.dialogs_loading = false,
            UiCommand::LoadChatMedia { peer, .. } => {
                self.chats.media_goal = None;
                if let Some(entry) = self.dialog_mut(&peer) {
                    entry.loading_before = None;
                }
            }
            cmd if cmd.auth_req_id().is_some() => {
                if cmd.auth_req_id() == self.auth.pending {
                    self.auth.pending = None;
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
        self.set_status(true, error);
    }

    /// Undoes [`Self::switch_namespace`] when its command never reached the worker, which
    /// therefore still runs the namespace the switch left.
    fn namespace_switch_not_sent(&mut self) {
        self.auth.pending_sign_in = None;
        let Some(previous) = self.accounts.switching_from.take() else {
            return;
        };
        let target = std::mem::replace(&mut self.active_namespace, previous);
        // Nothing will answer the dialog load the switch started.
        self.chats.dialogs_loading = false;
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
        if self.network.throughput_history.len() >= MAX_THROUGHPUT_SAMPLES {
            self.network.throughput_history.pop_front();
        }
        self.network.throughput_history.push_back(total_bps);
        if self.transfers.fx_completed
            && !self
                .transfers
                .live_snapshots
                .values()
                .any(|s| s.namespace == self.active_namespace && s.state.is_active())
        {
            self.transfers.fx_completed = false;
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
            TuiView::Transfers | TuiView::Queue => {
                self.transfers.live_snapshots.values().any(|s| {
                    s.namespace == self.active_namespace
                        && matches!(s.state, TransferState::Running | TransferState::Resolving)
                })
            }
            TuiView::Chats => {
                self.chats.dialogs_loading
                    || self
                        .chats
                        .dialogs
                        .iter()
                        .any(|d| d.loading_before.is_some())
            }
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

    /// Clears the status banner only if it is a dialog-refresh error, preserving info toasts
    /// and unrelated error banners (such as worker disconnect or transfer errors).
    pub(crate) fn clear_dialog_error_status(&mut self) {
        if self
            .status
            .as_ref()
            .is_some_and(|s| s.is_error && s.message.starts_with(DIALOG_REFRESH_ERROR_PREFIX))
        {
            self.status = None;
        }
    }

    pub(crate) fn dialog_mut(
        &mut self,
        peer: &tdl_protocol::PeerRefData,
    ) -> Option<&mut ChatEntry> {
        self.chats
            .dialogs
            .iter_mut()
            .find(|d| d.dialog.peer.kind == peer.kind && d.dialog.peer.id == peer.id)
    }

    /// Applies an asynchronous [`WorkerUpdate`] to the UI state.
    pub fn apply_worker_update(&mut self, upd: WorkerUpdate) {
        if self.accounts.session_changed
            && !matches!(
                &upd,
                WorkerUpdate::SessionOpened { .. }
                    | WorkerUpdate::NamespaceSwitchFailed { .. }
                    | WorkerUpdate::UpdateAvailable(_)
                    | WorkerUpdate::UpdateSkipFinished { .. }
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
            self.accounts.switching_from = None;
        }

        self.apply_current_update(upd);
    }

    fn invalidate_session(&mut self) {
        self.accounts.session_changed = true;
        self.clear_active_account_data(false);
        self.transfers.live_snapshots.clear();
        self.accounts.entries.clear();
        self.accounts.revisions.clear();
        self.accounts.selected = 0;
        self.transfers.show_detail = false;
        self.show_help = false;
        self.show_update = false;
        self.filter_query.clear();
        self.filter_active = false;
        self.status = None;
        self.toast = None;
    }

    fn profile_cleared(&mut self, req_id: u64) {
        // A previous request may finish while an unrelated dialog is open.
        self.transfers.live_snapshots.clear();
        self.clear_account_views(false);
        if let Some(p) = &mut self.auth.pending_sign_in
            && p.wait_for == PendingSignInWait::ProfileCleared(req_id)
            && p.namespace == self.active_namespace
        {
            // Another process could have signed in between cleanup and reopen.
            // Use the worker's next account inventory before starting any login.
            p.wait_for = PendingSignInWait::AccountsLoaded;
        } else if self.auth.pending_sign_in.is_none() && self.auth.modal.is_none() {
            self.set_status(false, "Local profile cleared");
        }
    }

    fn logged_out(&mut self, summary: &tdl_engine::LogoutSummary) {
        if summary.namespace == self.active_namespace {
            self.transfers.live_snapshots.clear();
            self.clear_active_account_data(false);
        }
        self.set_status(false, &summary.plain_summary());
    }

    fn finish_skip(&mut self, version: &str, result: Result<(), &str>) {
        let Some(offer) = self.pending_skip.take_if(|u| u.offer.latest == version) else {
            return;
        };
        match result {
            Ok(()) => self.set_status(false, &format!("Not offering tdln {version} again")),
            Err(message) => {
                // A newer release may have arrived while the file was being written.
                self.update.get_or_insert(offer);
                self.set_status(true, message);
            }
        }
    }

    fn finish_update(&mut self, version: &str, phase: UpdatePhase) {
        if let Some(update) = self.update.as_mut().filter(|u| u.offer.latest == version) {
            update.phase = phase;
            update.dismissed = false;
        }
    }

    fn session_opened(&mut self) {
        if self.accounts.session_changed {
            self.accounts.session_changed = false;
            self.set_status(false, "Account reopened");
        }
        // The switch is confirmed before the worker refreshes the account list.
        // The old list may predate a login in another process.
        if let Some(pending) = &mut self.auth.pending_sign_in
            && pending.wait_for == PendingSignInWait::SessionOpened
            && pending.namespace == self.active_namespace
        {
            pending.wait_for = PendingSignInWait::AccountsLoaded;
        }
    }

    fn resume_sign_in_after_refresh(&mut self) {
        let Some(pending) = self.auth.pending_sign_in.take_if(|p| {
            p.wait_for == PendingSignInWait::AccountsLoaded && p.namespace == self.active_namespace
        }) else {
            return;
        };
        if self.active_account_authenticated() {
            self.set_status(false, "This account is already signed in");
            return;
        }
        if self.accounts.error.is_some() {
            self.set_status(
                true,
                "Could not verify accounts. Refresh before signing in.",
            );
            return;
        }
        if self.active_account_has_profile_without_credentials() {
            let revision = self.accounts.revisions.get(&self.active_namespace).cloned();
            self.status = None;
            self.auth.modal = Some(AuthModal::ConfirmLogout {
                namespace: self.active_namespace.clone(),
                revision,
                next_sign_in: Some(pending.intent),
            });
            return;
        }
        self.open_deferred_sign_in(pending.intent);
    }
    fn switch_failed(&mut self, active_namespace: Namespace, message: &str) {
        self.active_namespace = active_namespace;
        self.chats.dialogs_loading = false;
        self.clear_auth_modal();
        self.set_status(true, message);
    }
    fn logout_failed(&mut self, message: &str) {
        self.auth.pending_sign_in = None;
        self.chats.dialogs_loading = false;
        for d in &mut self.chats.dialogs {
            d.loading_before = None;
        }
        self.set_status(true, message);
    }

    fn apply_current_update(&mut self, upd: WorkerUpdate) {
        match upd {
            WorkerUpdate::SessionChanged { .. } => self.invalidate_session(),
            WorkerUpdate::SessionReopenRequired { message, .. } => {
                self.invalidate_session();
                self.set_status(true, &message);
            }
            WorkerUpdate::SessionOpened { .. } => self.session_opened(),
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
                self.transfers.apply_tasks_loaded_at(tasks, Instant::now());
            }
            WorkerUpdate::HistoryLoaded { history, .. } => self.transfers.history = history,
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
                self.network.metrics(pool, ntp_offset_ms);
            }
            WorkerUpdate::NetworkDiagnosticsLoaded {
                pool,
                ntp_offset_ms,
                doctor,
                error,
                ..
            } => {
                self.network
                    .diagnostics(pool, ntp_offset_ms, doctor.map(|report| *report), error);
            }
            WorkerUpdate::AccountsLoaded {
                accounts,
                namespaces,
                revisions,
                error,
            } => {
                self.accounts.revisions = revisions;
                self.accounts
                    .merge(&self.active_namespace, accounts, namespaces, error);
                self.resume_sign_in_after_refresh();
            }
            // Gated on `requested`: a failure for a switch the UI already moved past must not
            // drag it back.
            WorkerUpdate::NamespaceSwitchFailed {
                active_namespace,
                message,
                ..
            } => self.switch_failed(active_namespace, &message),
            WorkerUpdate::LoggedOut(summary) => self.logged_out(&summary),
            WorkerUpdate::ProfileCleared { req_id, .. } => self.profile_cleared(req_id),
            WorkerUpdate::LogoutFailed { message, .. } => self.logout_failed(&message),
            WorkerUpdate::StatusBanner {
                is_error, message, ..
            } => {
                self.set_status(is_error, &message);
            }
            WorkerUpdate::UpdateAvailable(offer) => self.offer_update(offer),
            WorkerUpdate::UpdateSkipFinished { version, result } => {
                self.finish_skip(&version, result)
            }
            WorkerUpdate::UpdateInstalled { version } => {
                self.finish_update(&version, UpdatePhase::Installed)
            }
            WorkerUpdate::UpdateFailed { version, message } => self.finish_update(
                &version,
                UpdatePhase::Failed(sanitize_single_line(&message)),
            ),
        }
        self.clamp_active_selection();
    }

    /// Shows the banner for `offer`, unless an install is already underway or done.
    fn offer_update(&mut self, offer: UpdateOffer) {
        let busy = self
            .update
            .as_ref()
            .is_some_and(|u| matches!(u.phase, UpdatePhase::Installing | UpdatePhase::Installed));
        if busy
            || self.update.as_ref().is_some_and(|u| u.offer == offer)
            || self
                .pending_skip
                .as_ref()
                .is_some_and(|u| u.offer.latest == offer.latest)
        {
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
        self.chats.dialogs_loading = false;
        self.chats.dialogs_error = error;
        if self.chats.dialogs_error.is_none() {
            self.clear_dialog_error_status();
        }
        if !dialogs.is_empty() || self.chats.dialogs_error.is_none() {
            let mut prev_by_peer: HashMap<(PeerIdKind, i64), ChatEntry> = self
                .chats
                .dialogs
                .drain(..)
                .map(|e| ((e.dialog.peer.kind, e.dialog.peer.id), e))
                .collect();
            self.chats.dialogs = dialogs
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
                            loading_before: None,
                            error: None,
                        }
                    }
                })
                .collect();
        } else if let Some(ref err) = self.chats.dialogs_error {
            let message = format!("{DIALOG_REFRESH_ERROR_PREFIX}{err}");
            self.set_status(true, &message);
        }
    }
}

#[cfg(test)]
mod tests;
